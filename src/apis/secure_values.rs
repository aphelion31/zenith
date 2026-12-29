//! `secret.grafana.app`: secure values as resources, over the store of `src/secure.rs`. A value is
//! only ever written: no answer, error or record carries it.
//! Dependencies: secure, access, session. Main functions: router.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{BAD, namespace, within};
use crate::{AppState, access, error::Error, secure, session::Session};

const API: &str = "secret.grafana.app/v1beta1";
const PATH: &str = "/apis/secret.grafana.app/v1beta1/namespaces/{namespace}/securevalues";
/// What upstream calls the keeper that is the server itself.
const OWN_KEEPER: &str = "system";
const MISSING: Error = Error::new(StatusCode::NOT_FOUND, "Secure value not found");

pub fn router() -> Router<AppState> {
    Router::new()
        .route(PATH, get(list).post(create))
        .route(&format!("{PATH}/{{name}}"), get(one).put(replace).delete(remove))
}

/// Org Admins hold `secret.securevalues:*` unless it was taken from the role, anyone else by a
/// custom role. An empty name asks for all values.
async fn may(me: &Session, pool: &PgPool, action: &str, name: &str) -> Result<bool, Error> {
    let action = format!("secret.securevalues:{action}");
    if me.org_role == "Admin" {
        let lost: bool = sqlx::query_scalar("SELECT role_removed($1, $2, $3, ARRAY[$4])")
            .bind(me.org_id)
            .bind(&me.org_role)
            .bind(me.account_id)
            .bind(&action)
            .fetch_one(pool)
            .await?;
        if !lost {
            return Ok(true);
        }
    }
    let scope = match name {
        "" => String::new(),
        name => format!("secret.securevalues:uid:{name}"),
    };
    access::granted(me, pool, &action, &scope).await
}

async fn require(me: &Session, pool: &PgPool, action: &str, name: &str) -> Result<(), Error> {
    match may(me, pool, action, name).await? {
        true => Ok(()),
        false => Err(Error::new(
            StatusCode::FORBIDDEN,
            "You may not do this with secure values",
        )),
    }
}

fn resource(me: &Session, found: &secure::Listed) -> Value {
    let keeper = match found.keeper.as_str() {
        "" => OWN_KEEPER,
        keeper => keeper,
    };
    let mut spec = json!({ "description": found.description });
    if !found.reference.is_empty() {
        spec["ref"] = json!(found.reference);
    }
    json!({
        "apiVersion": API, "kind": "SecureValue",
        "metadata": { "name": found.name, "namespace": namespace(me.org_id) },
        "spec": spec,
        "status": { "version": found.version, "keeper": keeper },
    })
}

async fn find(pool: &PgPool, me: &Session, name: &str) -> Result<secure::Listed, Error> {
    let all = secure::stored(pool, me.org_id).await?;
    all.into_iter().find(|value| value.name == name).ok_or(MISSING)
}

/// What a body says. Parsed by hand: the words of a parser's complaint may quote what was sent.
struct Sent {
    name: String,
    description: Option<String>,
    value: Option<String>,
    reference: Option<String>,
}

fn sent(body: &[u8]) -> Result<Sent, Error> {
    let body: Value = serde_json::from_slice(body).map_err(|_| BAD)?;
    let text = |value: &Value| match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone()).filter(|text| !text.is_empty())),
        _ => Err(BAD),
    };
    let spec = &body["spec"];
    if spec["decrypters"].as_array().is_some_and(|list| !list.is_empty()) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "No service here decrypts secure values, leave spec.decrypters empty",
        ));
    }
    let description = text(&spec["description"])?;
    if description.as_ref().is_some_and(|text| text.chars().count() > 25) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A description is at most 25 characters",
        ));
    }
    Ok(Sent {
        name: text(&body["metadata"]["name"])?.unwrap_or_default(),
        description,
        value: text(&spec["value"])?,
        reference: text(&spec["ref"])?,
    })
}

/// A new name is a DNS subdomain of at most 40 characters, as upstream asks.
fn new_name(name: &str) -> bool {
    name.len() <= 40
        && name.split('.').all(|label| {
            let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
            edge(label.chars().next())
                && edge(label.chars().last())
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

async fn list(me: Session, State(pool): State<PgPool>, Path(asked): Path<String>) -> Result<Json<Value>, Error> {
    within(&me, &asked)?;
    let all = secure::stored(&pool, me.org_id).await?;
    let mut items = Vec::new();
    for value in &all {
        if may(&me, &pool, "read", &value.name).await? {
            items.push(resource(&me, value));
        }
    }
    // Nothing to show is not the same as not being allowed to look.
    if items.is_empty() {
        require(&me, &pool, "read", "").await?;
    }
    Ok(Json(
        json!({ "apiVersion": API, "kind": "SecureValueList", "metadata": {}, "items": items }),
    ))
}

async fn one(
    me: Session,
    State(pool): State<PgPool>,
    Path((asked, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &asked)?;
    require(&me, &pool, "read", &name).await?;
    Ok(Json(resource(&me, &find(&pool, &me, &name).await?)))
}

async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(asked): Path<String>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), Error> {
    within(&me, &asked)?;
    require(&me, &pool, "create", "").await?;
    let new = sent(&body)?;
    if !new_name(&new.name) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "A name is at most 40 lowercase letters, digits, dashes and dots",
        ));
    }
    if new.reference.is_some() {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "No keeper is active to take spec.ref",
        ));
    }
    let (Some(description), Some(value)) = (new.description, new.value) else {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "spec.description and spec.value are required",
        ));
    };
    let name = new.name.clone();
    let stored = secure::New {
        name: new.name,
        description,
        value,
        ..Default::default()
    };
    secure::create(&pool, me.org_id, stored).await?;
    Ok((
        StatusCode::CREATED,
        Json(resource(&me, &find(&pool, &me, &name).await?)),
    ))
}

/// A body without a value changes the description only.
async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path((asked, name)): Path<(String, String)>,
    body: Bytes,
) -> Result<Json<Value>, Error> {
    within(&me, &asked)?;
    require(&me, &pool, "write", &name).await?;
    let new = sent(&body)?;
    let old = find(&pool, &me, &name).await?;
    if !new.name.is_empty() && new.name != name {
        return Err(Error::new(StatusCode::BAD_REQUEST, "The name cannot be changed"));
    }
    // What was read may be sent back, a reference cannot be set or changed here.
    if new.reference.is_some_and(|reference| reference != old.reference) {
        return Err(Error::new(StatusCode::BAD_REQUEST, "spec.ref cannot be changed"));
    }
    let description = new.description.unwrap_or(old.description);
    match new.value {
        Some(_) if !old.reference.is_empty() => {
            return Err(Error::new(
                StatusCode::BAD_REQUEST,
                "A value cannot be set where spec.ref names it",
            ));
        }
        Some(value) => {
            let stored = secure::New {
                description,
                value,
                keeper: old.keeper,
                ..Default::default()
            };
            secure::renew(&pool, me.org_id, &name, stored).await?;
        }
        None => {
            sqlx::query("UPDATE secure_value SET description = $3, updated_at = now() WHERE org_id = $1 AND name = $2")
                .bind(me.org_id)
                .bind(&name)
                .bind(description)
                .execute(&pool)
                .await?;
        }
    }
    Ok(Json(resource(&me, &find(&pool, &me, &name).await?)))
}

async fn remove(
    me: Session,
    State(pool): State<PgPool>,
    Path((asked, name)): Path<(String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &asked)?;
    require(&me, &pool, "delete", &name).await?;
    let gone = resource(&me, &find(&pool, &me, &name).await?);
    secure::erase(&pool, me.org_id, &name).await?;
    Ok(Json(gone))
}

#[cfg(test)]
mod tests;
