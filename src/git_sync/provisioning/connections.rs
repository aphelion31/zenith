//! Connections in the shapes of `provisioning.grafana.app`, as upstream's connection pages call
//! them: a GitHub App, or an OAuth application of GitHub or another Git host.
//! Dependencies: git_sync (connections, app), table git_connection.
//! Main functions: router. Side effects: keeps and removes connections, calls Git hosts.

use crate::data::egress::Outgoing as _;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Answer, VERSION, admin, listed};
use crate::{
    AppState, apis,
    data::{Key, Secrets, http},
    error::Error,
    git_sync::{app, bad, connections, limits},
    session::Session,
};

const BASE: &str = "/apis/provisioning.grafana.app/v0alpha1/namespaces/{namespace}";

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route(&format!("{BASE}/connections"), get(list).post(create))
        .route(
            &format!("{BASE}/connections/{{name}}"),
            get(one).put(replace).delete(remove),
        )
        .route(&format!("{BASE}/connections/{{name}}/status"), get(one))
        .route(&format!("{BASE}/connections/{{name}}/authorize"), post(authorize))
        .route(&format!("{BASE}/connections/{{name}}/repositories"), get(repositories))
}

#[derive(sqlx::FromRow)]
struct Kept {
    name: String,
    kind: String,
    url: String,
    token: Vec<u8>,
    client_id: String,
    authorize_url: String,
    token_url: String,
    scope: String,
    spec: Option<Value>,
    generation: i64,
    created: String,
}

async fn kept(pool: &PgPool, org_id: i64) -> Result<Vec<Kept>, Error> {
    Ok(sqlx::query_as(
        "SELECT name, kind, url, token, client_id, authorize_url, token_url, scope, spec, generation,
             to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created
         FROM git_connection WHERE org_id = $1 ORDER BY name",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await?)
}

async fn find(pool: &PgPool, org_id: i64, name: &str) -> Result<Kept, Error> {
    kept(pool, org_id)
        .await?
        .into_iter()
        .find(|kept| kept.name == name)
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Connection not found"))
}

fn secrets_of(org_id: i64, kept: &Kept) -> Secrets {
    Key::from_env()
        .open(&connections::sealed_for(org_id, &kept.name), &kept.token)
        .unwrap_or_default()
}

fn shape(me: &Session, kept: &Kept) -> Value {
    let secrets = secrets_of(me.org_id, kept);
    // A token connection made before these pages reads as `github` without an app.
    let kind = if kept.kind == "githubApp" { "github" } else { &kept.kind };
    let spec = kept.spec.clone().unwrap_or_else(|| {
        let mut spec = json!({ "title": kept.name, "type": kind, "url": kept.url });
        if !kept.client_id.is_empty() {
            spec["oauth"] = json!({ "clientID": kept.client_id });
        }
        if kind == "gitOAuth" {
            spec["gitOAuth"] = json!({ "authURL": kept.authorize_url, "tokenURL": kept.token_url,
                                       "scopes": kept.scope.split_whitespace().collect::<Vec<_>>() });
        }
        spec
    });
    let mut secure = json!({});
    for (held, shown) in [
        ("private_key", "privateKey"),
        ("client_secret", "clientSecret"),
        ("token", "token"),
    ] {
        if secrets.contains_key(held) {
            secure[shown] = json!({ "name": shown });
        }
    }
    let ready = kept.kind == "githubApp" || secrets.contains_key("token");
    json!({
        "apiVersion": VERSION,
        "kind": "Connection",
        "metadata": { "name": kept.name, "namespace": apis::namespace(me.org_id), "uid": kept.name,
                      "generation": kept.generation, "resourceVersion": kept.generation.to_string(),
                      "creationTimestamp": kept.created },
        "spec": spec,
        "secure": secure,
        "status": {
            "observedGeneration": kept.generation,
            "health": { "healthy": ready },
            "conditions": [{ "type": "Ready", "status": if ready { "True" } else { "False" },
                             "reason": if ready { "Available" } else { "NotAuthorized" },
                             "message": if ready { "" } else { "Authorize the application at the Git host" },
                             "lastTransitionTime": kept.created }],
        },
    })
}

async fn list(me: Session, State(pool): State<PgPool>, Path(namespace): Path<String>) -> Answer {
    admin(&me, &namespace)?;
    let items = kept(&pool, me.org_id)
        .await?
        .iter()
        .map(|kept| shape(&me, kept))
        .collect();
    Ok(Json(listed("ConnectionList", items)))
}

type Named = Path<(String, String)>;

async fn one(me: Session, State(pool): State<PgPool>, Path((namespace, name)): Named) -> Answer {
    admin(&me, &namespace)?;
    Ok(Json(shape(&me, &find(&pool, me.org_id, &name).await?)))
}

/// What a sent connection comes to.
struct Sent {
    kind: &'static str,
    url: String,
    client_id: String,
    authorize_url: String,
    token_url: String,
    scope: String,
    secrets: Secrets,
}

async fn sent(pool: &PgPool, body: &Value, mut secrets: Secrets) -> Result<Sent, Error> {
    let spec = &body["spec"];
    let text = |value: &Value| value.as_str().unwrap_or_default().trim().to_owned();
    let asked = text(&spec["type"]);
    let types = limits(pool).await?.connection_types;
    let kind = match asked.as_str() {
        "github" => "githubApp",
        "githubOAuth" => "githubOAuth",
        "gitOAuth" => "gitOAuth",
        _ => return Err(bad("This server does not offer that type of connection")),
    };
    if !types.split(['|', ',']).any(|allowed| allowed.trim() == asked) {
        return Err(bad("This server does not allow that type of connection"));
    }
    let url = match text(&spec["url"]) {
        url if url.is_empty() && kind != "gitOAuth" => "https://github.com".to_owned(),
        url => url,
    };
    let url = reqwest::Url::parse(&url).map_err(|_| bad("Give the address the connection is for"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad("Give the address the connection is for"));
    }
    let private_key = text(&body["secure"]["privateKey"]["create"]);
    if !private_key.is_empty() {
        let pem = STANDARD
            .decode(private_key)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or(bad("The private key is sent in base64"))?;
        secrets.insert("private_key".into(), pem);
    }
    let client_secret = text(&body["secure"]["clientSecret"]["create"]);
    if !client_secret.is_empty() {
        secrets.insert("client_secret".into(), client_secret);
    }
    let client_id = text(&spec["oauth"]["clientID"]);
    let (mut authorize_url, mut token_url) = (text(&spec["gitOAuth"]["authURL"]), text(&spec["gitOAuth"]["tokenURL"]));
    let mut scope = spec["gitOAuth"]["scopes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    match kind {
        "githubApp" => {
            let app_id = text(&spec["github"]["appID"]);
            if app_id.is_empty() || text(&spec["github"]["installationID"]).is_empty() {
                return Err(bad("Give the app id and the installation id"));
            }
            if !secrets.contains_key("private_key") {
                return Err(bad("Give the private key of the app"));
            }
        }
        _ => {
            if client_id.is_empty() || !secrets.contains_key("client_secret") {
                return Err(bad("Give the client id and the client secret"));
            }
            if kind == "githubOAuth" {
                let github = |path: &str| url.join(path).map(String::from).unwrap_or_default();
                authorize_url = github("/login/oauth/authorize");
                token_url = github("/login/oauth/access_token");
                scope = "repo".into();
            }
            let web =
                |address: &str| reqwest::Url::parse(address).is_ok_and(|a| matches!(a.scheme(), "http" | "https"));
            if !web(&authorize_url) || !web(&token_url) {
                return Err(bad("Give the authorize and token addresses of the Git host"));
            }
        }
    }
    Ok(Sent {
        kind,
        url: url.as_str().trim_end_matches('/').to_owned(),
        client_id,
        authorize_url,
        token_url,
        scope,
        secrets,
    })
}

/// `?dryRun=All` checks without keeping, as the form does before it saves.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Saving {
    dry_run: String,
}

async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Path(namespace): Path<String>,
    Query(saving): Query<Saving>,
    Json(body): Json<Value>,
) -> Answer {
    admin(&me, &namespace)?;
    let new = sent(&pool, &body, Secrets::new()).await?;
    if !saving.dry_run.is_empty() {
        return Ok(Json(body));
    }
    let name = match body["metadata"]["name"].as_str().filter(|name| !name.is_empty()) {
        Some(name) => name.to_owned(),
        None => {
            let random: String = sqlx::query_scalar("SELECT substr(md5(gen_random_uuid()::text), 1, 8)")
                .fetch_one(&pool)
                .await?;
            format!("c{random}")
        }
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if name.len() > 100 || !name.chars().all(plain) {
        return Err(bad("A name is letters, digits, dots, dashes or underscores"));
    }
    let sealed = Key::from_env().seal(&connections::sealed_for(me.org_id, &name), &new.secrets)?;
    let done = sqlx::query(
        "INSERT INTO git_connection (org_id, name, kind, url, token, client_id, authorize_url, token_url, scope, spec)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) ON CONFLICT DO NOTHING",
    )
    .bind(me.org_id)
    .bind(&name)
    .bind(new.kind)
    .bind(&new.url)
    .bind(sealed)
    .bind(&new.client_id)
    .bind(&new.authorize_url)
    .bind(&new.token_url)
    .bind(&new.scope)
    .bind(&body["spec"])
    .execute(&pool)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Error::new(StatusCode::CONFLICT, "That name is taken"));
    }
    Ok(Json(shape(&me, &find(&pool, me.org_id, &name).await?)))
}

async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Named,
    Query(saving): Query<Saving>,
    Json(body): Json<Value>,
) -> Answer {
    admin(&me, &namespace)?;
    let old = find(&pool, me.org_id, &name).await?;
    // Secrets that are not sent again are kept.
    let new = sent(&pool, &body, secrets_of(me.org_id, &old)).await?;
    // Otherwise a kept key or token would be sent to another host.
    let sent_again =
        body["secure"]["privateKey"]["create"].is_string() || body["secure"]["clientSecret"]["create"].is_string();
    if (new.url != old.url || new.token_url != old.token_url) && !sent_again {
        return Err(bad("Give the secret again for another address"));
    }
    if !saving.dry_run.is_empty() {
        return Ok(Json(body));
    }
    let mut secrets = new.secrets;
    if new.url != old.url || new.token_url != old.token_url || new.client_id != old.client_id {
        for token in ["token", "refresh", "expires"] {
            secrets.remove(token);
        }
    }
    let sealed = Key::from_env().seal(&connections::sealed_for(me.org_id, &name), &secrets)?;
    sqlx::query(
        "UPDATE git_connection SET kind = $3, url = $4, token = $5, client_id = $6, authorize_url = $7,
             token_url = $8, scope = $9, spec = $10, generation = generation + 1
         WHERE org_id = $1 AND name = $2",
    )
    .bind(me.org_id)
    .bind(&name)
    .bind(new.kind)
    .bind(&new.url)
    .bind(sealed)
    .bind(&new.client_id)
    .bind(&new.authorize_url)
    .bind(&new.token_url)
    .bind(&new.scope)
    .bind(&body["spec"])
    .execute(&pool)
    .await?;
    Ok(Json(shape(&me, &find(&pool, me.org_id, &name).await?)))
}

async fn remove(me: Session, State(pool): State<PgPool>, Path((namespace, name)): Named) -> Answer {
    admin(&me, &namespace)?;
    let shown = shape(&me, &find(&pool, me.org_id, &name).await?);
    // Refuses one a repository still uses.
    let _ = connections::remove(me, State(pool), Path(name)).await?;
    Ok(Json(shown))
}

/// The page sends back the code the Git host gave it, which is traded for the token.
async fn authorize(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, name)): Named,
    Json(body): Json<Value>,
) -> Answer {
    admin(&me, &namespace)?;
    let code = body["spec"]["code"].as_str().unwrap_or_default();
    if code.is_empty() {
        return Err(bad("There is no authorization code"));
    }
    let back = body["spec"]["redirectURI"].as_str().unwrap_or_default();
    connections::exchange_code(&pool, me.org_id, &name, code, back).await?;
    Ok(Json(
        json!({ "apiVersion": VERSION, "kind": "ConnectionAuthorizeRequest",
                    "metadata": { "name": name }, "spec": { "code": "" }, "status": { "authorized": true } }),
    ))
}

/// The repositories the connection may read, which the wizard offers to pick from.
async fn repositories(me: Session, State(pool): State<PgPool>, Path((namespace, name)): Named) -> Answer {
    admin(&me, &namespace)?;
    let found = find(&pool, me.org_id, &name).await?;
    if found.kind == "gitOAuth" {
        return Ok(Json(listed("ExternalRepositoryList", Vec::new())));
    }
    // Resolved for an address below its own, as a repository would be.
    let token = connections::resolve(
        &pool,
        me.org_id,
        format!("{}{name}", connections::REFERENCE),
        &format!("{}/any", found.url),
    )
    .await
    .map_err(|_| Error::new(StatusCode::BAD_GATEWAY, "The Git host did not give a token"))?;
    let refused = || Error::new(StatusCode::BAD_GATEWAY, "The Git host did not list the repositories");
    let api = app::api(&found.url).map_err(|_| refused())?;
    let path = match found.kind.as_str() {
        "githubApp" => "installation/repositories?per_page=100",
        _ => "user/repos?per_page=100&sort=updated",
    };
    let answer: Value = http::guarded_client(&api)
        .await
        .map_err(|_| refused())?
        .get(format!("{api}/{path}"))
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "zenith")
        .bearer_auth(token)
        .send_cleaned()
        .await
        .map_err(|_| refused())?
        .json()
        .await
        .map_err(|_| refused())?;
    let all = answer
        .get("repositories")
        .unwrap_or(&answer)
        .as_array()
        .ok_or_else(refused)?;
    let items = all
        .iter()
        .map(|one| json!({ "name": one["name"], "owner": one["owner"]["login"], "url": one["html_url"] }))
        .collect();
    Ok(Json(listed("ExternalRepositoryList", items)))
}
