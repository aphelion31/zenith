//! Repositories in the shapes of `provisioning.grafana.app`, which upstream's provisioning page,
//! its wizard and its job views call.
//! Dependencies: git_sync, table git_sync.
//! Main functions: router. Side effects: adds, changes, reads and removes repositories.

use std::collections::{HashMap, HashSet};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    COLUMNS, New, Push, Repository, bad, check, contents, jobs, limits, owner, prune, put_file, refused, switched_on,
    tree, write,
};
use crate::{
    AppState, apis,
    data::{Key, Secrets},
    error::Error,
    session::Session,
    sso::Secret,
};

mod connections;
pub(super) mod files;
#[cfg(test)]
mod tests;

const BASE: &str = "/apis/provisioning.grafana.app/v0alpha1/namespaces/{namespace}";
const VERSION: &str = "provisioning.grafana.app/v0alpha1";
const REPOSITORY_LABEL: &str = "provisioning.grafana.app/repository";
/// The managed resources of a removed repository go with it, unless the page asks otherwise.
const REMOVE: &str = "remove-orphan-resources";

/// The name upstream knows a repository by; ones made before this page are numbered.
const NAME: &str = "coalesce(name, 'repository-' || id)";

/// The same where `git_sync s` is joined to another table with an id.
const JOINED_NAME: &str = "coalesce(s.name, 'repository-' || s.id)";

const PROTECTED: &str = "The branch is protected: turn off pushing to it and save through pull requests";

type Answer = Result<Json<Value>, Error>;
type Asked = Query<HashMap<String, String>>;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(&format!("{BASE}/settings"), get(settings))
        .route(&format!("{BASE}/stats"), get(stats))
        .merge(connections::router())
        .route(&format!("{BASE}/jobs"), get(active_jobs))
        .route(&format!("{BASE}/repositories"), get(list).post(create))
        .route(
            &format!("{BASE}/repositories/{{name}}"),
            get(one).put(replace).delete(remove),
        )
        .route(&format!("{BASE}/repositories/{{name}}/status"), get(one))
        .route(&format!("{BASE}/repositories/{{name}}/test"), post(test))
        .merge(files::router())
        .route(
            &format!("{BASE}/repositories/{{name}}/jobs"),
            get(job_list).post(job_create),
        )
        .route(&format!("{BASE}/repositories/{{name}}/jobs/{{uid}}"), get(job_one))
        .layer(axum::middleware::map_response(apis::refusals))
}

/// The namespace must be the caller's org, and the caller its Admin.
fn admin(me: &Session, namespace: &str) -> Result<(), Error> {
    apis::within(me, namespace)?;
    me.require_org_admin()
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Repository not found")
}

#[derive(sqlx::FromRow)]
struct Kept {
    id: i64,
    name: String,
    spec: Option<Value>,
    generation: i64,
    created: String,
}

async fn kept(pool: &PgPool, org_id: i64) -> Result<Vec<Kept>, Error> {
    let sql = format!(
        "SELECT id, {NAME} AS name, spec, generation,
             to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created
         FROM git_sync WHERE org_id = $1 ORDER BY id"
    );
    Ok(sqlx::query_as(&sql).bind(org_id).fetch_all(pool).await?)
}

async fn find(pool: &PgPool, me: &Session, name: &str) -> Result<(Kept, Repository), Error> {
    let kept = kept(pool, me.org_id)
        .await?
        .into_iter()
        .find(|kept| kept.name == name)
        .ok_or_else(missing)?;
    // Each handler says who may ask; the files are open to more than Admins.
    let sql = format!("SELECT {COLUMNS} FROM git_sync WHERE org_id = $1 AND id = $2");
    let found = sqlx::query_as(&sql)
        .bind(me.org_id)
        .bind(kept.id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(missing)?;
    Ok((kept, found))
}

/// The spec as it was sent, or else what the columns of an older repository say.
fn spec_of(kept: &Kept, found: &Repository) -> Value {
    if let Some(mut spec) = kept.spec.clone() {
        if let Some(map) = spec.as_object_mut() {
            map.remove("finalizers");
        }
        return spec;
    }
    let workflows = match (found.writable(), found.kind.as_str()) {
        (false, _) => json!([]),
        (true, "local") => json!(["write"]),
        (true, _) => json!(["write", "branch"]),
    };
    let mut spec = json!({
        "title": if found.folder.is_empty() { &kept.name } else { &found.folder },
        "type": found.kind,
        "sync": { "enabled": true, "intervalSeconds": i64::from(found.interval_minutes) * 60,
                  "target": if found.folder.is_empty() { "folderless" } else { "folder" } },
        "workflows": workflows,
    });
    spec[found.kind.as_str()] = match found.kind.as_str() {
        "local" => json!({ "path": found.url }),
        _ => json!({ "url": found.url, "branch": found.branch, "path": found.path }),
    };
    spec
}

/// What reading needs, out of a spec.
fn reading(spec: &Value, token: &str) -> Result<New, Error> {
    let text = |value: &Value| value.as_str().unwrap_or_default().trim().to_owned();
    let kind = text(&spec["type"]);
    if !["git", "github", "gitlab", "bitbucket", "local"].contains(&kind.as_str()) {
        return Err(bad("A repository is git, github, gitlab, bitbucket or local"));
    }
    let at = &spec[kind.as_str()];
    let seconds = spec["sync"]["intervalSeconds"].as_i64().unwrap_or(0);
    let folder = match spec["sync"]["target"].as_str() {
        Some("folder") => text(&spec["title"]),
        _ => String::new(),
    };
    let connection = text(&spec["connection"]["name"]);
    Ok(New {
        url: text(if kind == "local" { &at["path"] } else { &at["url"] }),
        token: match (token.is_empty(), connection.is_empty()) {
            (true, false) => format!("{}{connection}", super::connections::REFERENCE),
            _ => token.to_owned(),
        },
        path: text(&at["path"]).trim_matches('/').to_owned(),
        folder,
        interval_minutes: match seconds {
            ..=0 => 5,
            seconds => i32::try_from((seconds + 59) / 60).unwrap_or(i32::MAX),
        },
        branch: text(&at["branch"]),
        kind,
    })
}

fn typed_token(body: &Value) -> &str {
    body["secure"]["token"]["create"].as_str().unwrap_or_default()
}

/// (id, state, message, started and finished in milliseconds).
type Pulled = (i64, String, String, Option<i64>, Option<i64>);

async fn shape(pool: &PgPool, me: &Session, kept: &Kept, found: &Repository) -> Result<Value, Error> {
    // The last pull says how healthy the repository is.
    let last: Option<Pulled> = sqlx::query_as(
        "SELECT id, state, message, (extract(epoch FROM started_at) * 1000)::bigint,
             (extract(epoch FROM finished_at) * 1000)::bigint
         FROM git_sync_job WHERE sync_id = $1 AND action = 'pull' ORDER BY id DESC LIMIT 1",
    )
    .bind(kept.id)
    .fetch_optional(pool)
    .await?;
    let failed = last.as_ref().is_some_and(|job| job.1 == "error");
    let sync = match &last {
        Some((id, state, message, started, finished)) => json!({
            "state": state, "message": [message], "job": format!("job-{id}"),
            "started": started, "finished": finished,
        }),
        None => json!({ "state": "pending", "message": [] }),
    };
    let finalizers = kept.spec.as_ref().and_then(|spec| spec.get("finalizers"));
    let token = !token_is_empty(found);
    let hook: Option<i64> = sqlx::query_scalar("SELECT webhook_id FROM git_sync WHERE id = $1")
        .bind(kept.id)
        .fetch_one(pool)
        .await?;
    let webhook = match (hook, super::webhook_url(pool, kept.id).await) {
        (Some(id), Some(url)) => json!({ "id": id, "url": url, "subscribedEvents": ["push"] }),
        _ => json!({}),
    };
    Ok(json!({
        "apiVersion": VERSION,
        "kind": "Repository",
        "metadata": {
            "name": kept.name, "namespace": apis::namespace(me.org_id), "uid": kept.name,
            "generation": kept.generation, "resourceVersion": kept.generation.to_string(),
            "creationTimestamp": kept.created,
            "finalizers": finalizers.cloned().unwrap_or_else(|| json!(["cleanup", REMOVE])),
        },
        "spec": spec_of(kept, found),
        "secure": secure_names(found, token),
        "status": {
            "observedGeneration": kept.generation,
            "health": { "healthy": !failed, "message": last.filter(|_| failed).map(|job| vec![job.2]) },
            "sync": sync,
            "webhook": webhook,
            "conditions": [],
        },
    }))
}

/// Which secrets are set, never what they are.
fn secure_names(found: &Repository, token: bool) -> Value {
    let mut names = json!({});
    if token {
        names["token"] = json!({ "name": "token" });
    }
    let secrets = Key::from_env().open(&owner(found.org_id), &found.token);
    if secrets.is_ok_and(|secrets| secrets.contains_key(super::SIGNING_KEY)) {
        names["commitSigningKey"] = json!({ "name": super::SIGNING_KEY });
    }
    names
}

fn token_is_empty(found: &Repository) -> bool {
    Key::from_env()
        .open(&owner(found.org_id), &found.token)
        .map_or(true, |secrets| secrets.get("token").is_none_or(String::is_empty))
}

fn listed(kind: &str, items: Vec<Value>) -> Value {
    json!({ "apiVersion": VERSION, "kind": kind, "metadata": { "resourceVersion": "1" }, "items": items })
}

/// `metadata.name=x` of a field selector.
fn selected(asked: &HashMap<String, String>) -> Option<&str> {
    asked.get("fieldSelector")?.strip_prefix("metadata.name=")
}

async fn list(me: Session, State(pool): State<PgPool>, Path(namespace): Path<String>, Query(asked): Asked) -> Answer {
    admin(&me, &namespace)?;
    let wanted = selected(&asked);
    let mut items = Vec::new();
    for kept in kept(&pool, me.org_id).await? {
        if wanted.is_some_and(|name| name != kept.name) {
            continue;
        }
        let found = super::one(&pool, &me, kept.id).await?;
        items.push(shape(&pool, &me, &kept, &found).await?);
    }
    Ok(Json(listed("RepositoryList", items)))
}

type Named = Path<(String, String)>;

async fn one(me: Session, State(pool): State<PgPool>, Path((namespace, name)): Named) -> Answer {
    admin(&me, &namespace)?;
    let (kept, found) = find(&pool, &me, &name).await?;
    Ok(Json(shape(&pool, &me, &kept, &found).await?))
}

/// The spec with the finalizers of the metadata beside it, as it is stored.
fn stored(body: &Value) -> Value {
    let mut spec = body["spec"].clone();
    if let (Some(map), Some(finalizers)) = (spec.as_object_mut(), body["metadata"].get("finalizers")) {
        map.insert("finalizers".into(), finalizers.clone());
    }
    spec
}

/// The sealed secrets of a repository: what was typed, over what is already kept.
fn seal(org_id: i64, kept: &[u8], token: &str, key: &str) -> Result<Vec<u8>, Error> {
    let mut secrets = match kept {
        [] => Secrets::new(),
        kept => Key::from_env().open(&owner(org_id), kept)?,
    };
    for (name, typed) in [("token", token), (super::SIGNING_KEY, key)] {
        if !typed.is_empty() {
            secrets.insert(name.to_owned(), typed.to_owned());
        }
    }
    Key::from_env().seal(&owner(org_id), &secrets)
}

/// The signing key that was typed, once it is one this server can sign with.
fn typed_key(body: &Value) -> Result<&str, Error> {
    let key = body["secure"]["commitSigningKey"]["create"]
        .as_str()
        .unwrap_or_default();
    let method = body["spec"]["commit"]["signingMethod"].as_str().unwrap_or_default();
    if !["", "ssh"].contains(&method) {
        return Err(bad("Only SSH keys sign commits"));
    }
    if !key.is_empty() {
        super::sign::Key::read(key).map_err(refused)?;
    }
    Ok(key)
}

async fn create(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
    Path(namespace): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    admin(&me, &namespace)?;
    let limits = switched_on(&pool).await?;
    let new = reading(&body["spec"], typed_token(&body))?;
    let branch = check(&pool, &me, &limits, &new).await?;
    let taken = kept(&pool, me.org_id).await?;
    if limits.repositories > 0 && taken.len() >= limits.repositories {
        return Err(bad("This organization already reads as many repositories as allowed"));
    }
    let name = match body["metadata"]["name"].as_str().filter(|name| !name.is_empty()) {
        Some(name) => name.to_owned(),
        None => {
            let random: String = sqlx::query_scalar("SELECT substr(md5(gen_random_uuid()::text), 1, 8)")
                .fetch_one(&pool)
                .await?;
            format!("r{random}")
        }
    };
    let fits = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_';
    if name.len() > 63 || !name.chars().all(fits) {
        return Err(bad("A name is at most 63 lower case letters, digits, - or _"));
    }
    if taken.iter().any(|kept| kept.name == name) {
        return Err(Error::new(StatusCode::CONFLICT, "A repository of that name exists"));
    }
    sqlx::query(
        "INSERT INTO git_sync (org_id, url, token, path, folder, interval_minutes, kind, branch, name, spec, next_run)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
             CASE WHEN $10->'sync'->>'enabled' = 'false' THEN 'infinity' ELSE now() END)",
    )
    .bind(me.org_id)
    .bind(&new.url)
    .bind(seal(me.org_id, &[], &new.token, typed_key(&body)?)?)
    .bind(if new.kind == "local" { "" } else { new.path.as_str() })
    .bind(&new.folder)
    .bind(new.interval_minutes)
    .bind(&new.kind)
    .bind(branch)
    .bind(&name)
    .bind(stored(&body))
    .execute(&pool)
    .await?;
    let (kept, found) = find(&pool, &me, &name).await?;
    super::register_webhook(&pool, &secret, &found).await;
    Ok(Json(shape(&pool, &me, &kept, &found).await?))
}

async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Named,
    Json(body): Json<Value>,
) -> Answer {
    admin(&me, &namespace)?;
    let (kept, old) = find(&pool, &me, &name).await?;
    let limits = switched_on(&pool).await?;
    let typed = typed_token(&body);
    let new = reading(&body["spec"], typed)?;
    if new.kind != old.kind {
        return Err(bad("The type of a repository cannot be changed"));
    }
    let branch = check(&pool, &me, &limits, &new).await?;
    let sealed = seal(me.org_id, &old.token, &new.token, typed_key(&body)?)?;
    let done = sqlx::query(
        "UPDATE git_sync SET url = $3, token = $4, path = $5, folder = $6, interval_minutes = $7, branch = $8,
             name = $9, spec = $10, generation = generation + 1,
             next_run = CASE WHEN $10->'sync'->>'enabled' = 'false' THEN 'infinity' ELSE now() END
         WHERE org_id = $1 AND id = $2 AND NOT bootstrap",
    )
    .bind(me.org_id)
    .bind(kept.id)
    .bind(&new.url)
    .bind(sealed)
    .bind(if new.kind == "local" { "" } else { new.path.as_str() })
    .bind(&new.folder)
    .bind(new.interval_minutes)
    .bind(branch)
    .bind(&name)
    .bind(stored(&body))
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(bad(
            "The repository of the server's own settings cannot be changed here",
        ));
    }
    let (kept, found) = find(&pool, &me, &name).await?;
    Ok(Json(shape(&pool, &me, &kept, &found).await?))
}

async fn remove(me: Session, State(pool): State<PgPool>, Path((namespace, name)): Named) -> Answer {
    admin(&me, &namespace)?;
    let (kept, found) = find(&pool, &me, &name).await?;
    let shown = shape(&pool, &me, &kept, &found).await?;
    let takes = shown["metadata"]["finalizers"]
        .as_array()
        .is_some_and(|all| all.iter().any(|one| one == REMOVE));
    let bootstrap: bool = sqlx::query_scalar("SELECT bootstrap FROM git_sync WHERE id = $1")
        .bind(kept.id)
        .fetch_one(&pool)
        .await?;
    if takes && !bootstrap {
        let system = crate::provision::system(&pool, me.org_id)
            .await
            .map_err(|_| bad("No account to remove with"))?;
        prune(&pool, &system, kept.id, &[])
            .await
            .map_err(|_| bad("The dashboards of the repository were not all removed"))?;
    }
    if !bootstrap {
        super::remove_webhook(&pool, &found).await;
    }
    super::remove(&pool, &me, kept.id).await?;
    Ok(Json(shown))
}

/// Whether a spec could be read, without keeping it.
async fn test(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Named,
    Json(body): Json<Value>,
) -> Answer {
    admin(&me, &namespace)?;
    let limits = switched_on(&pool).await?;
    let tried = async {
        let new = reading(&body["spec"], typed_token(&body))?;
        let branch = check(&pool, &me, &limits, &new).await?;
        let kept = find(&pool, &me, &name)
            .await
            .map(|(_, old)| old.token)
            .unwrap_or_default();
        let token = seal(me.org_id, &kept, &new.token, typed_key(&body)?)?;
        let sync = Repository {
            id: 0,
            org_id: me.org_id,
            url: new.url,
            token,
            path: if new.kind == "local" { String::new() } else { new.path },
            folder: new.folder,
            interval_minutes: new.interval_minutes,
            last_run: None,
            last_result: String::new(),
            kind: new.kind,
            branch,
        };
        // The reason a host gives may hold the address, which may hold a secret.
        contents(&pool, &sync, &limits)
            .await
            .map_err(|_| bad("The repository was not read"))?;
        let writes = body["spec"]["workflows"]
            .as_array()
            .is_some_and(|all| all.iter().any(|one| one == "write"));
        if writes && sync.kind == "github" {
            let token = super::token(&pool, &sync).await.map_err(refused)?;
            if super::hosts::protected(&sync.url, &token, &sync.branch)
                .await
                .map_err(refused)?
            {
                return Err(bad(PROTECTED));
            }
        }
        Ok::<_, Error>(())
    };
    let answer = |success: bool, code: u16, errors: Value| json!({ "apiVersion": VERSION, "kind": "TestResults", "success": success, "code": code, "errors": errors });
    Ok(Json(match tried.await {
        Ok(()) => answer(true, 200, json!([])),
        Err(error) => {
            let kind = body["spec"]["type"].as_str().unwrap_or("git");
            let field = match error.to_string() == PROTECTED {
                true => "branch",
                false => "url",
            };
            let errors = json!([{ "type": "FieldValueInvalid", "field": format!("spec.{kind}.{field}"),
                                  "detail": error.to_string() }]);
            answer(false, error.status().as_u16(), errors)
        }
    }))
}

/// The jobs of an org, or of one repository of it.
async fn job_shapes(pool: &PgPool, me: &Session, repository: Option<&str>) -> Result<Vec<Value>, Error> {
    let sql = format!(
        "SELECT jsonb_build_object(
             'apiVersion', $3::text, 'kind', 'Job',
             'metadata', jsonb_build_object('name', 'job-' || j.id, 'uid', 'job-' || j.id,
                 'namespace', $4::text, 'resourceVersion', j.id::text,
                 'creationTimestamp', to_char(j.started_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                 'labels', jsonb_build_object($5::text, {JOINED_NAME})),
             'spec', jsonb_build_object('action', j.action, 'repository', {JOINED_NAME}),
             'status', jsonb_build_object('state', j.state, 'message', j.message,
                 'started', (extract(epoch FROM j.started_at) * 1000)::bigint,
                 'finished', (extract(epoch FROM j.finished_at) * 1000)::bigint,
                 'progress', CASE WHEN j.finished_at IS NULL THEN 0 ELSE 100 END,
                 'errors', CASE WHEN j.state = 'error' THEN jsonb_build_array(j.message) ELSE '[]'::jsonb END))
         FROM git_sync_job j JOIN git_sync s ON s.id = j.sync_id
         WHERE s.org_id = $1 AND ($2::text IS NULL OR {JOINED_NAME} = $2)
         ORDER BY j.id DESC LIMIT 100"
    );
    Ok(sqlx::query_scalar(&sql)
        .bind(me.org_id)
        .bind(repository)
        .bind(VERSION)
        .bind(apis::namespace(me.org_id))
        .bind(REPOSITORY_LABEL)
        .fetch_all(pool)
        .await?)
}

/// The jobs that have not ended.
async fn active_jobs(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Query(asked): Asked,
) -> Answer {
    admin(&me, &namespace)?;
    let label = format!("{REPOSITORY_LABEL}=");
    let repository = asked.get("labelSelector").and_then(|s| s.strip_prefix(&label));
    let wanted = selected(&asked);
    let mut items = job_shapes(&pool, &me, repository).await?;
    items
        .retain(|job| job["status"]["finished"].is_null() && wanted.is_none_or(|name| job["metadata"]["name"] == name));
    Ok(Json(listed("JobList", items)))
}

async fn job_list(me: Session, State(pool): State<PgPool>, Path((namespace, name)): Named) -> Answer {
    admin(&me, &namespace)?;
    find(&pool, &me, &name).await?;
    Ok(Json(listed("JobList", job_shapes(&pool, &me, Some(&name)).await?)))
}

async fn job_one(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name, uid)): Path<(String, String, String)>,
) -> Answer {
    admin(&me, &namespace)?;
    job_shapes(&pool, &me, Some(&name))
        .await?
        .into_iter()
        .find(|job| job["metadata"]["uid"] == uid.as_str())
        .map(Json)
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Job not found"))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Export {
    branch: String,
    message: String,
    path: String,
    resources: Vec<Value>,
}

/// A folder's title as the name of its directory.
fn directory_name(title: &str) -> String {
    let kept = |c: char| {
        if c.is_alphanumeric() || " -_".contains(c) {
            c
        } else {
            '-'
        }
    };
    title.chars().map(kept).collect::<String>().trim().to_owned()
}

/// Writes the metadata files of the folders a dashboard is in, so that they keep their uids, and
/// answers with its directory and each folder on the way with its own.
async fn folders_of(
    pool: &PgPool,
    me: &Session,
    found: &Repository,
    uid: &str,
    message: &str,
    branch: Option<&str>,
    written: &mut HashSet<String>,
) -> Result<(String, Vec<(String, String)>), String> {
    let database = |_| "The database did not answer".to_owned();
    // The outermost first, without the folder the repository itself reads into.
    let chain: Vec<(String, String)> = sqlx::query_as(
        "WITH RECURSIVE up AS (
             SELECT f.*, 1 AS depth FROM dashboard d JOIN folder f ON f.id = d.folder_id
                 WHERE d.org_id = $1 AND d.uid = $2
             UNION ALL SELECT f.*, up.depth + 1 FROM folder f JOIN up ON f.id = up.parent_id WHERE up.depth < 20)
         SELECT uid, title FROM up
         WHERE uid NOT IN (SELECT coalesce(name, '') FROM git_sync WHERE org_id = $1) ORDER BY depth DESC",
    )
    .bind(me.org_id)
    .bind(uid)
    .fetch_all(pool)
    .await
    .map_err(database)?;
    let (mut directory, mut passed) = (String::new(), Vec::new());
    for (folder, title) in chain {
        let mut name = directory_name(&title);
        // Folders may share a title, or differ in what a directory cannot keep.
        let siblings: Vec<String> = sqlx::query_scalar(
            "SELECT other.title FROM folder f JOIN folder other ON other.org_id = f.org_id
                 AND other.parent_id IS NOT DISTINCT FROM f.parent_id AND other.id <> f.id
                 WHERE f.org_id = $1 AND f.uid = $2",
        )
        .bind(me.org_id)
        .bind(&folder)
        .fetch_all(pool)
        .await
        .map_err(database)?;
        let lower = name.to_lowercase();
        let taken = siblings
            .iter()
            .any(|other| directory_name(other).to_lowercase() == lower);
        if name.is_empty() || taken {
            name = format!("{name}-{folder}");
        }
        directory = format!("{directory}{name}");
        if written.insert(folder.clone()) {
            let file = match found.path.as_str() {
                "" => format!("{directory}/{}", tree::METADATA),
                below => format!("{below}/{directory}/{}", tree::METADATA),
            };
            let content = format!("{:#}\n", tree::resource(&folder, &title));
            put_file(pool, found, &file, Some(&content), message, branch)
                .await
                .map_err(|error| error.to_string())?;
        }
        passed.push((folder, directory.clone()));
        directory.push('/');
    }
    Ok((directory, passed))
}

/// Writes dashboards no repository holds into this one, all of them or the named ones.
async fn export(
    pool: &PgPool,
    me: &Session,
    kept: &Kept,
    found: &Repository,
    asked: &Export,
) -> Result<String, String> {
    let database = |_| "The database did not answer".to_owned();
    if !asked.path.trim_matches('/').is_empty() {
        return Err("A folder of the push cannot be chosen yet".into());
    }
    let spec = spec_of(kept, found);
    let branch = files::target(&spec, &found.branch, &asked.branch).map_err(|error| error.to_string())?;
    let named: Vec<&str> = asked.resources.iter().filter_map(|one| one["name"].as_str()).collect();
    let uids: Vec<String> = sqlx::query_scalar(
        "SELECT uid FROM dashboard d WHERE org_id = $1 AND ($2 OR uid = ANY($3)) AND NOT EXISTS (
             SELECT 1 FROM git_sync_dashboard m JOIN git_sync s ON s.id = m.sync_id
             WHERE s.org_id = d.org_id AND m.uid = d.uid) ORDER BY id",
    )
    .bind(me.org_id)
    .bind(asked.resources.is_empty())
    .bind(&named)
    .fetch_all(pool)
    .await
    .map_err(database)?;
    // ponytail: one commit and one read of the repository each. Batch them when an export is slow.
    let mut folders = HashSet::new();
    for uid in &uids {
        let message = match asked.message.trim() {
            "" => format!("Add dashboard {uid}"),
            message => message.to_owned(),
        };
        let (directory, passed) = folders_of(pool, me, found, uid, &message, branch, &mut folders).await?;
        let push = Push {
            message: asked.message.clone(),
            branch: branch.map(str::to_owned),
            directory,
        };
        let written = write(pool, me, found.id, uid, push)
            .await
            .map_err(|error| format!("{uid}: {error}"))?;
        // On the branch that is read it is this repository's from now on.
        if branch.is_none() {
            let path = written["path"].as_str().unwrap_or_default();
            let path = path.strip_prefix(&found.path).unwrap_or(path).trim_start_matches('/');
            sqlx::query(
                "INSERT INTO git_sync_dashboard (sync_id, uid, path) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(found.id)
            .bind(uid)
            .bind(path)
            .execute(pool)
            .await
            .map_err(database)?;
            for (folder, directory) in passed {
                sqlx::query(
                    "INSERT INTO git_sync_folder (sync_id, uid, path) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(found.id)
                .bind(folder)
                .bind(directory)
                .execute(pool)
                .await
                .map_err(database)?;
            }
        }
    }
    Ok(format!("Pushed {} dashboards", uids.len()))
}

/// Starts a pull, a push or a migration and answers with its job, which the page then watches.
async fn job_create(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Named,
    Json(body): Json<Value>,
) -> Answer {
    admin(&me, &namespace)?;
    let (kept, found) = find(&pool, &me, &name).await?;
    let action = match body["action"].as_str() {
        Some(action @ ("pull" | "push" | "migrate")) => action.to_owned(),
        _ => return Err(bad("A job is pull, push or migrate")),
    };
    let asked: Export = serde_json::from_value(body[action.as_str()].clone()).unwrap_or_default();
    let limits = switched_on(&pool).await?;
    let job = jobs::start(&pool, kept.id, &action).await?;
    let uid = format!("job-{job}");
    let (running, caller) = (pool.clone(), me.clone());
    tokio::spawn(async move {
        let done = async {
            if action == "pull" {
                return super::run_pull(&running, &found, &limits, job).await;
            }
            let mut done = export(&running, &caller, &kept, &found, &asked).await;
            // A migration then reads the repository, which is from then on what counts.
            if action == "migrate" && done.is_ok() {
                return super::run_pull(&running, &found, &limits, job).await;
            }
            if let Ok(message) = &mut done
                && !asked.branch.is_empty()
            {
                message.push_str(&format!(" to {}", asked.branch));
            }
            jobs::finish(&running, job, &done).await
        };
        if let Err(error) = done.await {
            tracing::warn!(%error, "a job of a repository");
        }
    });
    job_shapes(&pool, &me, Some(&name))
        .await?
        .into_iter()
        .find(|job| job["metadata"]["uid"] == uid.as_str())
        .map(Json)
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Job not found"))
}

/// What the page asks before anything: the repositories and what may be added.
async fn settings(me: Session, State(pool): State<PgPool>, Path(namespace): Path<String>) -> Answer {
    apis::within(&me, &namespace)?;
    let limits = limits(&pool).await?;
    let sql = format!("SELECT {COLUMNS} FROM git_sync WHERE org_id = $1 ORDER BY id");
    let found: Vec<Repository> = sqlx::query_as(&sql).bind(me.org_id).fetch_all(&pool).await?;
    let kept = kept(&pool, me.org_id).await?;
    let items: Vec<Value> = kept
        .iter()
        .filter_map(|kept| {
            let found = found.iter().find(|found| found.id == kept.id)?;
            let spec = spec_of(kept, found);
            Some(json!({
                "name": kept.name, "title": spec["title"], "type": spec["type"],
                "target": spec["sync"]["target"], "workflows": spec["workflows"],
                "branch": found.branch, "path": found.path,
                // The address may hold a secret, so only an Admin is told it.
                "url": me.require_org_admin().is_ok().then_some(&found.url),
            }))
        })
        .collect();
    let split = |list: &str| -> Vec<String> { list.split(['|', ',']).map(|one| one.trim().to_owned()).collect() };
    let types: Vec<String> = split(&limits.types)
        .into_iter()
        .filter(|kind| ["git", "github", "gitlab", "bitbucket", "local"].contains(&kind.as_str()))
        .collect();
    Ok(Json(json!({
        "apiVersion": VERSION,
        "kind": "RepositoryViewList",
        "items": if limits.enabled { items } else { Vec::new() },
        "allowedTargets": split(&limits.targets),
        "availableRepositoryTypes": types,
        "availableConnectionTypes": split(&limits.connection_types)
            .into_iter()
            .filter(|kind| ["github", "githubOAuth", "gitOAuth"].contains(&kind.as_str()))
            .collect::<Vec<_>>(),
        "availableResources": [{ "group": "dashboard.grafana.app", "kind": "Dashboard", "resource": "dashboards" }],
        "allowImageRendering": false,
        "maxRepositories": limits.repositories,
    })))
}

async fn stats(me: Session, State(pool): State<PgPool>, Path(namespace): Path<String>) -> Answer {
    admin(&me, &namespace)?;
    let (dashboards, folders): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM dashboard WHERE org_id = $1), (SELECT count(*) FROM folder WHERE org_id = $1)",
    )
    .bind(me.org_id)
    .fetch_one(&pool)
    .await?;
    let sql = format!(
        "SELECT {JOINED_NAME}, count(d.id) FROM git_sync s
         JOIN git_sync_dashboard m ON m.sync_id = s.id
         JOIN dashboard d ON d.org_id = s.org_id AND d.uid = m.uid
         WHERE s.org_id = $1 GROUP BY s.id"
    );
    let managed: Vec<(String, i64)> = sqlx::query_as(&sql).bind(me.org_id).fetch_all(&pool).await?;
    let count = |resource: &str, count: i64| {
        let group = if resource == "folders" {
            "folder.grafana.app"
        } else {
            "dashboard.grafana.app"
        };
        json!({ "group": group, "resource": resource, "count": count })
    };
    let owned: i64 = managed.iter().map(|(_, count)| count).sum();
    let managed: Vec<Value> = managed
        .into_iter()
        .map(|(name, held)| json!({ "kind": "repo", "id": name, "stats": [count("dashboards", held)] }))
        .collect();
    Ok(Json(json!({
        "apiVersion": VERSION,
        "kind": "ResourceStats",
        "instance": [count("dashboards", dashboards), count("folders", folders)],
        "managed": managed,
        "unmanaged": [count("dashboards", dashboards - owned), count("folders", folders)],
    })))
}
