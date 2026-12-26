//! Contact points over the provisioning API. Credentials are sealed at rest and never sent back.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, put},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{notification::Notification, send};
use crate::{
    AppState,
    data::{Key, Secrets},
    error::Error,
    session::Session,
};

const PATH: &str = "/api/v1/provisioning/contact-points";
const REDACTED: &str = "[REDACTED]";
/// The settings that decide where a credential is sent.
const ADDRESSES: [&str; 8] = [
    "url",
    "apiUrl",
    "api_url",
    "endpointUrl",
    "brokerUrl",
    "sts_url",
    "oauth2.token_url",
    "oauth2.proxy_config.proxy_url",
];
const NOT_FOUND: Error = Error::new(StatusCode::NOT_FOUND, "No contact point with this uid");
const IN_USE: Error = Error::new(
    StatusCode::CONFLICT,
    "A notification policy or alert rule still uses this contact point",
);

pub fn router() -> Router<AppState> {
    Router::new()
        .route(PATH, get(list).post(create))
        .route(&format!("{PATH}/{{uid}}"), put(update).delete(remove))
}

/// Whether the org has a contact point of this name.
pub async fn exists(pool: &PgPool, org_id: i64, name: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM contact_point WHERE org_id = $1 AND name = $2)")
        .bind(org_id)
        .bind(name)
        .fetch_one(pool)
        .await
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContactPoint {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "type")]
    kind: String,
    settings: Map<String, Value>,
    #[serde(default)]
    disable_resolve_message: bool,
}

#[derive(sqlx::FromRow)]
pub struct Row {
    pub uid: String,
    pub name: String,
    pub kind: String,
    pub settings: Value,
    pub secrets: Vec<u8>,
    pub disable_resolve: bool,
}

/// Ties a sealed blob to one row of one org.
pub fn owner(org_id: i64, uid: &str) -> String {
    format!("contact:{org_id}:{uid}")
}

impl Row {
    pub fn secrets(&self, key: &Key, org_id: i64) -> Result<Secrets, Error> {
        key.open(&owner(org_id, &self.uid), &self.secrets)
    }

    /// Plain settings and credentials together, as the integrations read them.
    pub fn all_settings(&self, key: &Key, org_id: i64) -> Result<Map<String, Value>, Error> {
        let mut settings = self.settings.as_object().cloned().unwrap_or_default();
        for (name, value) in self.secrets(key, org_id)? {
            if !name.ends_with(crate::secure::MARK) {
                settings.insert(name, Value::String(value));
            }
        }
        Ok(settings)
    }
}

async fn rows(pool: &PgPool, org_id: i64) -> Result<Vec<Row>, Error> {
    Ok(sqlx::query_as(
        "SELECT uid, name, kind, settings, secrets, disable_resolve FROM contact_point
         WHERE org_id = $1 ORDER BY name, id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?)
}

#[derive(Deserialize)]
pub struct Filter {
    pub name: Option<String>,
}

pub async fn list(me: Session, State(pool): State<PgPool>, Query(filter): Query<Filter>) -> Result<Json<Value>, Error> {
    let key = Key::from_env();
    let mut found = Vec::new();
    for row in rows(&pool, me.org_id).await? {
        if filter.name.as_ref().is_some_and(|name| *name != row.name) {
            continue;
        }
        let mut settings = row.settings.as_object().cloned().unwrap_or_default();
        let secrets = row.secrets(&key, me.org_id)?.into_keys();
        for name in secrets.filter(|name| !name.ends_with(crate::secure::MARK)) {
            settings.insert(name, json!(REDACTED));
        }
        found.push(ContactPoint {
            uid: row.uid,
            name: row.name,
            kind: row.kind,
            settings,
            disable_resolve_message: row.disable_resolve,
        });
    }
    Ok(Json(json!(found)))
}

/// The public API nests OAuth 2 under `http_config`, it is kept one level up.
fn lift_oauth2(settings: &mut Map<String, Value>) {
    if let Some(config) = settings.get_mut("http_config").and_then(Value::as_object_mut)
        && let Some(oauth) = config.remove("oauth2")
    {
        if config.is_empty() {
            settings.remove("http_config");
        }
        settings.insert("oauth2".into(), oauth);
    }
    for name in ["oauth2.client_secret", "oauth2.tls_config.clientKey"] {
        if let Some(secret) = settings.remove(&format!("http_config.{name}")) {
            settings.insert(name.into(), secret);
        }
    }
}

/// Checks a contact point and splits its settings into the plain part and the credentials.
/// The stored credentials fill in the ones that came back redacted, unless the address changed:
/// otherwise an editor could point the contact point elsewhere and be sent a password.
fn split(
    point: &ContactPoint,
    old_plain: &Map<String, Value>,
    stored: &Secrets,
) -> Result<(Map<String, Value>, Secrets), Error> {
    let refuse = |problem| Error::new(StatusCode::BAD_REQUEST, problem);
    if point.name.trim().is_empty() || point.name.len() > 190 {
        return Err(refuse("A contact point needs a name of at most 190 characters"));
    }
    let mut plain = point.settings.clone();
    lift_oauth2(&mut plain);
    let mut secrets = Secrets::new();
    // Whether a stored credential came back redacted and is used again.
    let mut carried = false;
    // A credential inside an object, such as `tlsConfig.clientKey`, is stored under its dotted name.
    for name in send::secret_settings(&point.kind) {
        if let Some((outer, path)) = name.split_once('.') {
            let (parent, field) = match path.rsplit_once('.') {
                Some((parent, field)) => (format!("/{}", parent.replace('.', "/")), field),
                None => (String::new(), path),
            };
            if let Some(object) = plain.get_mut(outer).and_then(|value| value.pointer_mut(&parent))
                && let Some(value) = object.as_object_mut().and_then(|object| object.remove(field))
            {
                plain.insert((*name).to_owned(), value);
            }
        }
        let Some(value) = plain.remove(*name) else {
            continue;
        };
        let value = match value.as_str() {
            Some(REDACTED) => {
                carried |= !ADDRESSES.contains(name) && stored.contains_key(*name);
                stored.get(*name).cloned()
            }
            Some(text) => Some(text.to_owned()),
            None => return Err(refuse("Credentials must be text")),
        };
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            secrets.insert((*name).to_owned(), value);
        }
    }
    let mut whole = plain.clone();
    whole.extend(secrets.iter().map(|(name, value)| (name.clone(), json!(value))));
    let address = |plain: &Map<String, Value>, secrets: &Secrets, name: &str| {
        let value = secrets.get(name).map(String::as_str);
        value
            .or_else(|| {
                let mut path = name.split('.');
                let first = plain.get(path.next()?)?;
                path.try_fold(first, |value, field| value.get(field))?.as_str()
            })
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    if carried
        && ADDRESSES
            .iter()
            .any(|name| address(old_plain, stored, name) != address(&plain, &secrets, name))
    {
        return Err(refuse("Enter the credentials again when the address changes"));
    }
    send::check(&point.kind, &whole).map_err(refuse)?;
    Ok((plain, secrets))
}

/// `unified_alerting.allowed_integrations` names the types that may be set up, all when unset.
async fn allowed(pool: &PgPool, kind: &str) -> Result<(), Error> {
    let refused: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM server_setting WHERE key = 'unified_alerting.allowed_integrations'
             AND lower($1) <> ALL(string_to_array(lower(replace(value, ' ', '')), ',')))",
    )
    .bind(kind)
    .fetch_one(pool)
    .await?;
    if refused {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "This server does not allow this type of contact point",
        ));
    }
    Ok(())
}

fn valid_uid(uid: &str) -> bool {
    uid.len() <= 40 && uid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// One receiver of a provisioning file: written when new, rewritten when it is there.
pub async fn provision(me: Session, pool: PgPool, uid: &str, point: Value) -> anyhow::Result<()> {
    let point: ContactPoint = serde_json::from_value(point)?;
    if find(&pool, me.org_id, uid).await.is_ok() {
        let _ = update(me, State(pool), Path(uid.to_owned()), Json(point)).await?;
    } else {
        let _ = create(me, State(pool), Json(point)).await?;
    }
    Ok(())
}

pub async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(mut point): Json<ContactPoint>,
) -> Result<(StatusCode, Json<Value>), Error> {
    if !every(&me, &pool).await?.0 {
        return Err(refused());
    }
    allowed(&pool, &point.kind).await?;
    if !valid_uid(&point.uid) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A uid is at most 40 letters, digits, dashes or underscores",
        ));
    }
    if point.uid.is_empty() {
        point.uid = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&pool)
            .await?;
    }
    let (plain, mut secrets) = split(&point, &Map::new(), &Secrets::new())?;
    crate::secure::refer(&pool, &me, &Secrets::new(), &mut secrets).await?;
    let sealed = Key::from_env().seal(&owner(me.org_id, &point.uid), &secrets)?;
    let done = sqlx::query(
        "INSERT INTO contact_point (org_id, uid, name, kind, settings, secrets, disable_resolve)
         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&point.uid)
    .bind(&point.name)
    .bind(&point.kind)
    .bind(Value::Object(plain.clone()))
    .bind(sealed)
    .bind(point.disable_resolve_message)
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(StatusCode::CONFLICT, "This uid is already taken"));
    }
    // What was stored, not what was sent: a credential inside an object is not echoed either.
    point.settings = plain;
    for name in secrets.into_keys() {
        point.settings.insert(name, json!(REDACTED));
    }
    Ok((StatusCode::ACCEPTED, Json(json!(point))))
}

/// Refuses to take away the last integration of a name that a policy or a rule still sends to.
async fn keep_routed(pool: &PgPool, org_id: i64, uid: &str, name: &str) -> Result<(), Error> {
    keep_routed_without(pool, org_id, &[uid.to_owned()], name, None).await
}

/// `keep_routed` for several contact points going away together, with `tree` as the default policy
/// tree will be, when that changes too.
pub(super) async fn keep_routed_without(
    pool: &PgPool,
    org_id: i64,
    uids: &[String],
    name: &str,
    tree: Option<&Value>,
) -> Result<(), Error> {
    let orphaned: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM contact_point WHERE org_id = $1 AND name = $3 AND uid <> ALL($2))
             AND (jsonb_path_exists(COALESCE($4, (SELECT tree FROM notification_policy WHERE org_id = $1), '{}'),
                 '$.**.receiver ? (@ == $name)', jsonb_build_object('name', $3::text))
             OR EXISTS (SELECT 1 FROM policy_tree WHERE org_id = $1 AND jsonb_path_exists(
                 tree, '$.**.receiver ? (@ == $name)', jsonb_build_object('name', $3::text)))
             OR EXISTS (SELECT 1 FROM alert_rule WHERE org_id = $1
                 AND spec -> 'notification_settings' ->> 'receiver' = $3))",
    )
    .bind(org_id)
    .bind(uids)
    .bind(name)
    .bind(tree)
    .fetch_one(pool)
    .await?;
    if orphaned {
        return Err(IN_USE);
    }
    Ok(())
}

async fn find(pool: &PgPool, org_id: i64, uid: &str) -> Result<Row, Error> {
    rows(pool, org_id)
        .await?
        .into_iter()
        .find(|row| row.uid == uid)
        .ok_or(NOT_FOUND)
}

pub async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(point): Json<ContactPoint>,
) -> Result<(StatusCode, Json<Value>), Error> {
    let old = find(&pool, me.org_id, &uid).await?;
    // Renaming could put the integration into a contact point of someone else.
    if !permit(&me, &pool, &old.name).await? && old.name != point.name {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "You may not rename this contact point",
        ));
    }
    allowed(&pool, &point.kind).await?;
    if old.name != point.name {
        keep_routed(&pool, me.org_id, &uid, &old.name).await?;
    }
    let key = Key::from_env();
    // Credentials only carry over within one type, they mean something else in another.
    let stored = if old.kind == point.kind {
        old.secrets(&key, me.org_id)?
    } else {
        Secrets::new()
    };
    let old_plain = old.settings.as_object().cloned().unwrap_or_default();
    let (plain, mut secrets) = split(&point, &old_plain, &stored)?;
    crate::secure::refer(&pool, &me, &stored, &mut secrets).await?;
    let sealed = key.seal(&owner(me.org_id, &uid), &secrets)?;
    sqlx::query(
        "UPDATE contact_point SET name = $3, kind = $4, settings = $5, secrets = $6, disable_resolve = $7
         WHERE org_id = $1 AND uid = $2",
    )
    .bind(me.org_id)
    .bind(&uid)
    .bind(&point.name)
    .bind(&point.kind)
    .bind(Value::Object(plain))
    .bind(sealed)
    .bind(point.disable_resolve_message)
    .execute(&pool)
    .await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "message": "Contact point updated" })),
    ))
}

pub async fn remove(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<StatusCode, Error> {
    let old = find(&pool, me.org_id, &uid).await?;
    permit(&me, &pool, &old.name).await?;
    keep_routed(&pool, me.org_id, &uid, &old.name).await?;
    sqlx::query("DELETE FROM contact_point WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(&uid)
        .execute(&pool)
        .await?;
    Ok(StatusCode::ACCEPTED)
}

/// Whether the session may change every contact point, by its org role unless that was taken from
/// it, or by a custom role. Also whether its role lost it.
async fn every(me: &Session, pool: &PgPool) -> Result<(bool, bool), Error> {
    const WRITE: &str = "alert.notifications:write";
    let lost: bool = sqlx::query_scalar("SELECT role_removed($1, $2, $3, ARRAY[$4])")
        .bind(me.org_id)
        .bind(&me.org_role)
        .bind(me.account_id)
        .bind(WRITE)
        .fetch_one(pool)
        .await?;
    let by_role = !lost && me.require_editor().is_ok();
    Ok((by_role || crate::access::granted(me, pool, WRITE, "").await?, lost))
}

/// What the session may do with one contact point: 0 nothing, 2 change it, 4 also say who may. The
/// org role or a custom role gives that for all of them, a permission on the contact point for one.
pub(crate) async fn level(me: &Session, pool: &PgPool, name: &str) -> Result<i32, Error> {
    let (all, lost) = every(me, pool).await?;
    let admin = me.org_role == "Admin";
    if admin && !lost {
        return Ok(4);
    }
    // An Admin who lost it keeps only what names them or their teams.
    let role = if admin { "" } else { me.org_role.as_str() };
    let own: Option<i32> = sqlx::query_scalar(
        "SELECT resource_level(org_id, 'receivers', id, $3, $4) FROM receiver_resource
         WHERE org_id = $1 AND name = $2",
    )
    .bind(me.org_id)
    .bind(name)
    .bind(me.account_id)
    .bind(role)
    .fetch_optional(pool)
    .await?;
    Ok(own.unwrap_or(0).max(if all { 2 } else { 0 }))
}

fn refused() -> Error {
    Error::new(StatusCode::FORBIDDEN, "You may not change this contact point")
}

/// Refuses unless the session may change this contact point. Says whether it may change any.
async fn permit(me: &Session, pool: &PgPool, name: &str) -> Result<bool, Error> {
    if every(me, pool).await?.0 {
        return Ok(true);
    }
    if level(me, pool, name).await? >= 2 {
        return Ok(false);
    }
    Err(refused())
}

/// The integrations of every receiver by name, as the pages of the frontend read them: a credential
/// is left out of `settings` and only named in `secureFields`.
pub async fn receivers(pool: &PgPool, org_id: i64) -> Result<BTreeMap<String, Vec<Value>>, Error> {
    let key = Key::from_env();
    let mut found: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in rows(pool, org_id).await? {
        let mut settings = row.settings.as_object().cloned().unwrap_or_default();
        let secrets = row.secrets(&key, org_id)?.into_keys();
        let mut secure = Map::new();
        for name in secrets.filter(|name| !name.ends_with(crate::secure::MARK)) {
            // The catalogue of the frontend nests OAuth 2 as the public API does.
            let name = match name.starts_with("oauth2.") {
                true => format!("http_config.{name}"),
                false => name,
            };
            secure.insert(name, json!(true));
        }
        // Whatever is a credential today stays out, however it was stored.
        for name in send::secret_settings(&row.kind) {
            settings.remove(*name);
        }
        if let Some(oauth) = settings.remove("oauth2") {
            settings.insert("http_config".into(), json!({ "oauth2": oauth }));
        }
        found.entry(row.name).or_default().push(json!({
            "uid": row.uid, "type": row.kind, "version": "v1", "disableResolveMessage": row.disable_resolve,
            "settings": settings, "secureFields": secure,
        }));
    }
    // The empty one exists for as long as a tree sends to it.
    let empty = crate::alerting::policies::EMPTY_RECEIVER;
    if !found.contains_key(empty)
        && (crate::alerting::policies::load(pool, org_id).await?.receiver == empty
            || routed(pool, org_id, empty).await?)
    {
        found.insert(empty.to_owned(), Vec::new());
    }
    Ok(found)
}

/// One integration of a receiver as the frontend writes it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Integration {
    #[serde(default)]
    uid: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    settings: Map<String, Value>,
    /// The stored credentials to keep.
    #[serde(default)]
    secure_fields: BTreeMap<String, bool>,
    #[serde(default)]
    disable_resolve_message: bool,
}

impl Integration {
    fn point(self, uid: String, name: &str) -> ContactPoint {
        let mut settings = self.settings;
        for (field, kept) in self.secure_fields {
            if kept {
                settings.entry(field).or_insert_with(|| json!(REDACTED));
            }
        }
        ContactPoint {
            uid,
            name: name.to_owned(),
            kind: self.kind,
            settings,
            disable_resolve_message: self.disable_resolve_message,
        }
    }
}

/// The plain settings and credentials to store or send with, given what is stored already.
async fn prepare(
    me: &Session,
    pool: &PgPool,
    old: Option<&Row>,
    point: &ContactPoint,
) -> Result<(Map<String, Value>, Secrets), Error> {
    allowed(pool, &point.kind).await?;
    let same = old.filter(|old| old.kind == point.kind);
    let stored = match same {
        Some(old) => old.secrets(&Key::from_env(), me.org_id)?,
        None => Secrets::new(),
    };
    let old_plain = old
        .and_then(|old| old.settings.as_object().cloned())
        .unwrap_or_default();
    let (plain, mut secrets) = split(point, &old_plain, &stored)?;
    crate::secure::refer(pool, me, &stored, &mut secrets).await?;
    Ok((plain, secrets))
}

/// Whether a policy or a rule sends to this name.
async fn routed(pool: &PgPool, org_id: i64, name: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM notification_policy WHERE org_id = $1 AND jsonb_path_exists(
                 tree, '$.**.receiver ? (@ == $name)', jsonb_build_object('name', $2::text)))
             OR EXISTS (SELECT 1 FROM policy_tree WHERE org_id = $1 AND jsonb_path_exists(
                 tree, '$.**.receiver ? (@ == $name)', jsonb_build_object('name', $2::text)))
             OR EXISTS (SELECT 1 FROM alert_rule WHERE org_id = $1
                 AND spec -> 'notification_settings' ->> 'receiver' = $2)",
    )
    .bind(org_id)
    .bind(name)
    .fetch_one(pool)
    .await
}

/// Creates the receiver `title`, or replaces the one called `old`, all integrations at once. A new
/// title is followed by the policies and rules that send to the old one.
pub async fn save_receiver(
    me: &Session,
    pool: &PgPool,
    old: Option<&str>,
    title: &str,
    integrations: Vec<Integration>,
) -> Result<(), Error> {
    match old {
        Some(old) if !permit(me, pool, old).await? && old != title => {
            return Err(Error::new(
                StatusCode::FORBIDDEN,
                "You may not rename this contact point",
            ));
        }
        Some(_) => {}
        None if !every(me, pool).await?.0 => return Err(refused()),
        None => {}
    }
    let all = rows(pool, me.org_id).await?;
    let before: Vec<&Row> = all.iter().filter(|row| Some(row.name.as_str()) == old).collect();
    if old.is_some() && before.is_empty() {
        return Err(NOT_FOUND);
    }
    if old != Some(title) && all.iter().any(|row| row.name == title) {
        return Err(Error::new(StatusCode::CONFLICT, "A contact point of this name exists"));
    }
    if integrations.is_empty() {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A contact point needs an integration",
        ));
    }
    let mut made = Vec::new();
    for one in integrations {
        let was = before.iter().find(|row| row.uid == one.uid).copied();
        // An unknown uid is not taken over, it could be that of another receiver.
        let uid = match was {
            Some(row) => row.uid.clone(),
            None => {
                sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
                    .fetch_one(pool)
                    .await?
            }
        };
        let point = one.point(uid, title);
        let (plain, secrets) = prepare(me, pool, was, &point).await?;
        let sealed = Key::from_env().seal(&owner(me.org_id, &point.uid), &secrets)?;
        made.push((point, plain, sealed));
    }

    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM contact_point WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(old)
        .execute(&mut *tx)
        .await?;
    for (point, plain, sealed) in made {
        sqlx::query(
            "INSERT INTO contact_point (org_id, uid, name, kind, settings, secrets, disable_resolve)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(me.org_id)
        .bind(&point.uid)
        .bind(title)
        .bind(&point.kind)
        .bind(Value::Object(plain))
        .bind(sealed)
        .bind(point.disable_resolve_message)
        .execute(&mut *tx)
        .await?;
    }
    if let Some(old) = old.filter(|old| *old != title) {
        // The permissions follow the new name.
        sqlx::query("UPDATE receiver_resource SET name = $3 WHERE org_id = $1 AND name = $2")
            .bind(me.org_id)
            .bind(old)
            .bind(title)
            .execute(&mut *tx)
            .await?;
        super::policies::rewrite(&mut tx, me.org_id, |policy| {
            if policy.receiver == old {
                policy.receiver = title.to_owned();
            }
        })
        .await?;
        sqlx::query(
            "UPDATE alert_rule SET spec = jsonb_set(spec, '{notification_settings,receiver}', to_jsonb($3::text))
             WHERE org_id = $1 AND spec -> 'notification_settings' ->> 'receiver' = $2",
        )
        .bind(me.org_id)
        .bind(old)
        .bind(title)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn remove_receiver(me: &Session, pool: &PgPool, title: &str) -> Result<(), Error> {
    permit(me, pool, title).await?;
    if routed(pool, me.org_id, title).await? {
        return Err(IN_USE);
    }
    sqlx::query("DELETE FROM contact_point WHERE org_id = $1 AND name = $2")
        .bind(me.org_id)
        .bind(title)
        .execute(pool)
        .await?;
    Ok(())
}

/// Sends one test alert through an integration that may not be saved yet. The outer error refuses
/// the request, the inner one is why it did not arrive.
pub async fn try_out(
    me: &Session,
    pool: &PgPool,
    receiver: &str,
    integration: Integration,
    note: &Notification,
) -> Result<Result<(), String>, Error> {
    let any = permit(me, pool, receiver).await?;
    // Without the right to all of them, only the credentials of this one are used.
    let was = find(pool, me.org_id, &integration.uid)
        .await
        .ok()
        .filter(|row| any || row.name == receiver);
    let uid = was.as_ref().map(|row| row.uid.clone()).unwrap_or_default();
    let point = integration.point(uid, receiver);
    let (mut settings, secrets) = prepare(me, pool, was.as_ref(), &point).await?;
    for (name, value) in secrets {
        if !name.ends_with(crate::secure::MARK) {
            settings.insert(name, Value::String(value));
        }
    }
    Ok(send::attempt(pool, me.org_id, &point.kind, &settings, note).await)
}

/// Makes a contact point with one webhook, for tests that need a name to send to.
#[cfg(test)]
pub async fn webhook(pool: &PgPool, uid: &str, name: &str) {
    let point = json!({ "uid": uid, "name": name, "type": "webhook", "settings": { "url": "http://hook.test" } });
    let (status, body) = crate::tests::call(pool, "POST", PATH, Some("superadmin"), Some(point)).await;
    assert_eq!(status, 202, "{body}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    const POLICIES: &str = "/api/v1/provisioning/policies";
    const ADMIN: Option<&str> = Some("superadmin");

    fn hook(uid: &str, name: &str) -> Value {
        json!({ "uid": uid, "name": name, "type": "webhook",
            "settings": { "url": "http://127.0.0.1:9/x", "username": "u", "password": "hunter2" } })
    }

    #[sqlx::test]
    async fn credentials_are_sealed_redacted_and_kept(pool: PgPool) {
        let (status, made) = call(&pool, "POST", PATH, ADMIN, Some(hook("a", "ops"))).await;
        assert_eq!((status, &made["settings"]["password"]), (202, &json!(REDACTED)));
        assert_eq!(call(&pool, "POST", PATH, ADMIN, Some(hook("a", "ops"))).await.0, 409);
        let (_, listed) = call(&pool, "GET", PATH, ADMIN, None).await;
        assert_eq!(listed[0]["settings"]["password"], REDACTED);
        assert!(!listed.to_string().contains("hunter2"));

        let mut back = listed[0].clone();
        back["settings"]["username"] = json!("v");
        let one = format!("{PATH}/a");
        assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(back)).await.0, 202);
        let org: i64 = sqlx::query_scalar("SELECT org_id FROM contact_point")
            .fetch_one(&pool)
            .await
            .unwrap();
        let row = find(&pool, org, "a").await.unwrap();
        assert!(!row.settings.to_string().contains("hunter2"));
        let all = row.all_settings(&Key::from_env(), org).unwrap();
        assert_eq!((&all["password"], &all["username"]), (&json!("hunter2"), &json!("v")));
        assert!(exists(&pool, org, "ops").await.unwrap());
        assert!(!exists(&pool, org + 1, "ops").await.unwrap());

        for bad in [
            json!({ "name": "x", "type": "pigeon", "settings": {} }),
            json!({ "name": "x", "type": "webhook", "settings": {} }),
            json!({ "name": " ", "type": "webhook", "settings": { "url": "http://h" } }),
            json!({ "name": "x", "type": "webhook", "uid": "a b", "settings": { "url": "http://h" } }),
        ] {
            assert_eq!(
                call(&pool, "POST", PATH, ADMIN, Some(bad.clone())).await.0,
                400,
                "{bad}"
            );
        }
    }

    #[sqlx::test]
    async fn a_credential_inside_an_object_is_sealed_too(pool: PgPool) {
        let mut point = hook("a", "ops");
        point["settings"] = json!({ "url": "http://127.0.0.1:9/x", "hmacConfig": { "secret": "s3cret" } });
        let (status, made) = call(&pool, "POST", PATH, ADMIN, Some(point)).await;
        assert_eq!(status, 202, "{made}");
        assert!(!made.to_string().contains("s3cret"));
        let plain: String = sqlx::query_scalar("SELECT settings::text FROM contact_point")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(!plain.contains("s3cret"), "{plain}");
        // What was read can be written back and keeps the secret.
        let back = call(&pool, "GET", PATH, ADMIN, None).await.1[0].clone();
        assert_eq!(back["settings"]["hmacConfig.secret"], REDACTED);
        let one = format!("{PATH}/a");
        assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(back.clone())).await.0, 202);
        // Written inside its object again, it still does not follow a new address.
        let mut moved = back;
        moved["settings"] = json!({ "url": "http://127.0.0.2:9/x", "hmacConfig": { "secret": REDACTED } });
        assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(moved)).await.0, 400);
    }

    #[sqlx::test]
    async fn a_credential_does_not_follow_a_new_address(pool: PgPool) {
        assert_eq!(call(&pool, "POST", PATH, ADMIN, Some(hook("a", "ops"))).await.0, 202);
        let one = format!("{PATH}/a");
        let mut moved = hook("a", "ops");
        moved["settings"] = json!({ "url": "http://127.0.0.2:9/x", "username": "u", "password": REDACTED });
        let (status, reply) = call(&pool, "PUT", &one, ADMIN, Some(moved.clone())).await;
        assert_eq!(status, 400);
        assert_eq!(reply["message"], "Enter the credentials again when the address changes");
        moved["settings"]["password"] = json!("new");
        assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(moved)).await.0, 202);

        // The address is itself a credential here, the token goes to the endpoint.
        let slack = |endpoint: Option<&str>, token: &str| {
            let mut body = json!({ "uid": "s", "name": "chat", "type": "slack",
                "settings": { "token": token, "recipient": "#ops" } });
            if let Some(endpoint) = endpoint {
                body["settings"]["endpointUrl"] = json!(endpoint);
            }
            body
        };
        assert_eq!(call(&pool, "POST", PATH, ADMIN, Some(slack(None, "t"))).await.0, 202);
        let one = format!("{PATH}/s");
        let elsewhere = slack(Some("http://127.0.0.2:9/x"), REDACTED);
        assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(elsewhere)).await.0, 400);
        assert_eq!(
            call(&pool, "PUT", &one, ADMIN, Some(slack(None, REDACTED))).await.0,
            202
        );
    }

    #[sqlx::test]
    async fn the_server_may_allow_only_some_types(pool: PgPool) {
        sqlx::query("INSERT INTO server_setting VALUES ('unified_alerting.allowed_integrations', 'Email, slack')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(call(&pool, "POST", PATH, ADMIN, Some(hook("a", "ops"))).await.0, 400);
        let mail = json!({ "name": "m", "type": "email", "settings": { "addresses": "a@example.com" } });
        assert_eq!(call(&pool, "POST", PATH, ADMIN, Some(mail)).await.0, 202);
    }

    #[sqlx::test]
    async fn a_receiver_the_policies_name_stays(pool: PgPool) {
        for uid in ["a", "b"] {
            assert_eq!(call(&pool, "POST", PATH, ADMIN, Some(hook(uid, "ops"))).await.0, 202);
        }
        let tree = json!({ "receiver": "default", "routes": [{ "receiver": "ops" }] });
        assert_eq!(call(&pool, "PUT", POLICIES, ADMIN, Some(tree)).await.0, 202);
        let (a, b) = (format!("{PATH}/a"), format!("{PATH}/b"));
        assert_eq!(call(&pool, "DELETE", &a, ADMIN, None).await.0, 202);
        assert_eq!(call(&pool, "DELETE", &b, ADMIN, None).await.0, 409);
        assert_eq!(call(&pool, "PUT", &b, ADMIN, Some(hook("b", "new"))).await.0, 409);
        assert_eq!(call(&pool, "DELETE", POLICIES, ADMIN, None).await.0, 202);
        assert_eq!(call(&pool, "DELETE", &b, ADMIN, None).await.0, 202);
        assert_eq!(call(&pool, "DELETE", &b, ADMIN, None).await.0, 404);
    }

    #[sqlx::test]
    async fn viewers_read_only_and_orgs_do_not_share_them(pool: PgPool) {
        assert_eq!(call(&pool, "POST", PATH, ADMIN, Some(hook("a", "ops"))).await.0, 202);
        let one = format!("{PATH}/a");
        assert_eq!(call(&pool, "GET", PATH, Some("user"), None).await.0, 200);
        for (method, target) in [("POST", PATH), ("PUT", &one), ("DELETE", &one)] {
            let body = (method != "DELETE").then(|| hook("c", "ops"));
            assert_eq!(call(&pool, method, target, Some("user"), body).await.0, 403, "{method}");
        }
        let org = call(&pool, "POST", "/api/orgs", ADMIN, Some(json!({ "name": "Ops" })))
            .await
            .1;
        let switch = format!("/api/user/using/{}", org["orgId"]);
        assert_eq!(call(&pool, "POST", &switch, ADMIN, None).await.0, 200);
        assert_eq!(call(&pool, "GET", PATH, ADMIN, None).await.1, json!([]));
        assert_eq!(call(&pool, "PUT", &one, ADMIN, Some(hook("a", "x"))).await.0, 404);
        assert_eq!(call(&pool, "DELETE", &one, ADMIN, None).await.0, 404);
    }
}
