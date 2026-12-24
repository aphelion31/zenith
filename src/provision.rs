//! File provisioning: data sources and dashboards from YAML files in `paths.provisioning`.
//! It creates and updates what it created itself, and never deletes or overwrites anything else.

use std::path::{Path, PathBuf};

use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{AppState, dashboards, data, session::Session, sso::Secret};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/admin/provisioning/datasources/reload", post(reload_datasources))
        .route("/api/admin/provisioning/dashboards/reload", post(reload_dashboards))
}

#[derive(Clone, Copy)]
pub enum Kind {
    DataSources,
    Dashboards,
}

impl Kind {
    fn folder(self) -> &'static str {
        match self {
            Self::DataSources => "datasources",
            Self::Dashboards => "dashboards",
        }
    }
}

/// Applies the files of one kind and returns what could not be applied.
pub async fn run(pool: &PgPool, secret: &Secret, kind: Kind) -> Vec<String> {
    let root: Option<String> =
        match sqlx::query_scalar("SELECT value FROM server_setting WHERE key = 'paths.provisioning'")
            .fetch_optional(pool)
            .await
        {
            Ok(root) => root,
            Err(error) => return vec![error.to_string()],
        };
    let Some(root) = root.map(PathBuf::from) else {
        return Vec::new();
    };
    let mut problems = Vec::new();
    for file in files(&root.join(kind.folder()), &["yaml", "yml"]) {
        let parsed = std::fs::read_to_string(&file)
            .map_err(|error| error.to_string())
            .and_then(|text| serde_yaml_ng::from_str::<Value>(&text).map_err(|error| error.to_string()));
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(error) => {
                problems.push(format!("{}: {error}", file.display()));
                continue;
            }
        };
        let list = match kind {
            Kind::DataSources => "datasources",
            Kind::Dashboards => "providers",
        };
        for entry in parsed[list].as_array().into_iter().flatten() {
            let org_id = entry["orgId"].as_i64().unwrap_or(1);
            match kind {
                Kind::DataSources => {
                    if let Err(error) = data_source(pool, secret, org_id, entry).await {
                        problems.push(format!("{}: {error}", file.display()));
                    }
                }
                Kind::Dashboards => provider(pool, secret, org_id, &root, entry, &mut problems).await,
            }
        }
    }
    problems
}

/// The files directly in `folder` with one of the extensions, in name order.
fn files(folder: &Path, extensions: &[&str]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extensions.contains(&extension))
        })
        .collect();
    found.sort();
    found
}

/// The account that provisioned objects belong to. It is disabled, so nothing can sign in as it.
async fn system(pool: &PgPool, org_id: i64) -> anyhow::Result<Session> {
    let mut tx = pool.begin().await?;
    let account_id: i64 = sqlx::query_scalar(
        "INSERT INTO account (email, name, is_admin, current_org_id, is_service, is_disabled)
         SELECT 'provisioning-' || id, 'Provisioning', false, id, true, true FROM org WHERE id = $1
         ON CONFLICT (email) DO UPDATE SET name = excluded.name RETURNING id",
    )
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| anyhow::anyhow!("org {org_id} does not exist"))?;
    sqlx::query("INSERT INTO org_member (org_id, account_id, role) VALUES ($1, $2, 'Viewer') ON CONFLICT DO NOTHING")
        .bind(org_id)
        .bind(account_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Session {
        account_id,
        email: format!("provisioning-{org_id}"),
        name: "Provisioning".into(),
        is_admin: false,
        org_id,
        org_role: "Admin".into(),
    })
}

/// Whether the definition has to be written. Refuses objects that provisioning did not create.
async fn due(pool: &PgPool, kind: Kind, org_id: i64, uid: &str, tag: &[u8]) -> anyhow::Result<bool> {
    let exists = match kind {
        Kind::DataSources => "SELECT EXISTS (SELECT 1 FROM data_source WHERE org_id = $1 AND uid = $2)",
        Kind::Dashboards => "SELECT EXISTS (SELECT 1 FROM dashboard WHERE org_id = $1 AND uid = $2)",
    };
    let exists: bool = sqlx::query_scalar(exists)
        .bind(org_id)
        .bind(uid)
        .fetch_one(pool)
        .await?;
    let applied: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT tag FROM provisioned WHERE org_id = $1 AND kind = $2 AND uid = $3")
            .bind(org_id)
            .bind(kind.folder())
            .bind(uid)
            .fetch_optional(pool)
            .await?;
    match applied {
        None if exists => anyhow::bail!("{uid} exists and was not created by provisioning, left alone"),
        Some(applied) => Ok(!exists || applied != tag),
        None => Ok(true),
    }
}

async fn record(pool: &PgPool, kind: Kind, org_id: i64, uid: &str, tag: &[u8]) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO provisioned (org_id, kind, uid, tag) VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id, kind, uid) DO UPDATE SET tag = excluded.tag",
    )
    .bind(org_id)
    .bind(kind.folder())
    .bind(uid)
    .bind(tag)
    .execute(pool)
    .await?;
    Ok(())
}

async fn data_source(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value) -> anyhow::Result<()> {
    let uid = entry["uid"]
        .as_str()
        .filter(|uid| !uid.is_empty())
        .ok_or_else(|| anyhow::anyhow!("every data source needs a uid"))?;
    // Keyed, because the definition may hold passwords.
    let tag = secret.tag(entry.to_string().as_bytes());
    if due(pool, Kind::DataSources, org_id, uid, &tag).await? {
        let me = system(pool, org_id).await?;
        data::provision(me, pool.clone(), uid, entry.clone()).await?;
        record(pool, Kind::DataSources, org_id, uid, &tag).await?;
    }
    Ok(())
}

/// One dashboard provider: every JSON file in `options.path`, into one folder.
async fn provider(pool: &PgPool, secret: &Secret, org_id: i64, root: &Path, entry: &Value, problems: &mut Vec<String>) {
    let Some(path) = entry["options"]["path"].as_str() else {
        problems.push("a dashboard provider needs options.path".into());
        return;
    };
    // A relative path starts at the provisioning folder, an absolute one replaces it.
    for file in files(&root.join(path), &["json"]) {
        if let Err(error) = dashboard(pool, secret, org_id, entry, &file).await {
            problems.push(format!("{}: {error}", file.display()));
        }
    }
}

async fn dashboard(pool: &PgPool, secret: &Secret, org_id: i64, entry: &Value, file: &Path) -> anyhow::Result<()> {
    let mut data: Value = serde_json::from_str(&std::fs::read_to_string(file)?)?;
    let uid = data["uid"]
        .as_str()
        .filter(|uid| !uid.is_empty())
        .ok_or_else(|| anyhow::anyhow!("every dashboard needs a uid"))?
        .to_owned();
    let folder = entry["folder"].as_str().filter(|title| !title.is_empty());
    let folder_uid = entry["folderUid"].as_str().filter(|uid| !uid.is_empty());
    let tag = secret.tag(json!([folder, folder_uid, data]).to_string().as_bytes());
    if due(pool, Kind::Dashboards, org_id, &uid, &tag).await? {
        let me = system(pool, org_id).await?;
        if let Some(map) = data.as_object_mut() {
            map.remove("id");
        }
        dashboards::provision(me, pool.clone(), data, folder, folder_uid).await?;
        record(pool, Kind::Dashboards, org_id, &uid, &tag).await?;
    }
    Ok(())
}

async fn reload(me: Session, pool: PgPool, secret: Secret, kind: Kind) -> (StatusCode, Json<Value>) {
    if me.require_admin().is_err() {
        let message = json!({ "message": "Only a superadmin can do this" });
        return (StatusCode::FORBIDDEN, Json(message));
    }
    let problems = run(&pool, &secret, kind).await;
    if problems.is_empty() {
        return (StatusCode::OK, Json(json!({ "message": "Provisioning applied" })));
    }
    let reply = json!({ "message": "Some definitions were not applied", "problems": problems });
    (StatusCode::BAD_REQUEST, Json(reply))
}

async fn reload_datasources(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
) -> (StatusCode, Json<Value>) {
    reload(me, pool, secret, Kind::DataSources).await
}

async fn reload_dashboards(
    me: Session,
    State(pool): State<PgPool>,
    State(secret): State<Secret>,
) -> (StatusCode, Json<Value>) {
    reload(me, pool, secret, Kind::Dashboards).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access::testing::*, platform};

    const SOURCES: &str = "/api/admin/provisioning/datasources/reload";
    const BOARDS: &str = "/api/admin/provisioning/dashboards/reload";

    /// A fresh provisioning folder, named in the settings.
    async fn folder(pool: &PgPool, name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("zenith-{name}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("datasources")).unwrap();
        std::fs::create_dir_all(root.join("dashboards")).unwrap();
        std::fs::create_dir_all(root.join("json")).unwrap();
        let path = root.to_str().unwrap().to_owned();
        let settings = platform::read(|name| (name == "ZENITH_PATHS_PROVISIONING").then(|| path.clone())).unwrap();
        platform::store(pool, &settings).await.unwrap();
        root
    }

    fn sources(root: &Path, url: &str) {
        let yaml = format!(
            "apiVersion: 1\ndatasources:\n  - name: Metrics\n    uid: metrics\n    type: prometheus\n    \
             url: {url}\n    secureJsonData:\n      httpHeaderValue1: hidden\n"
        );
        std::fs::write(root.join("datasources/main.yaml"), yaml).unwrap();
    }

    #[sqlx::test]
    async fn data_sources_are_applied_once_updated_on_change_and_never_removed(pool: PgPool) {
        let root_dir = folder(&pool, "sources").await;
        sources(&root_dir, "http://one.example");
        assert_eq!(status(&pool, "POST", SOURCES, USER, Value::Null).await, 403);
        let one = "/api/datasources/uid/metrics";
        for _ in 0..2 {
            root(&pool, "POST", SOURCES, Value::Null).await;
        }
        let found = root(&pool, "GET", one, Value::Null).await;
        assert_eq!(
            (&found["url"], &found["version"]),
            (&json!("http://one.example"), &json!(1))
        );
        assert_eq!(found["secureJsonFields"]["httpHeaderValue1"], true);
        sources(&root_dir, "http://two.example");
        root(&pool, "POST", SOURCES, Value::Null).await;
        assert_eq!(root(&pool, "GET", one, Value::Null).await["url"], "http://two.example");
        std::fs::remove_file(root_dir.join("datasources/main.yaml")).unwrap();
        root(&pool, "POST", SOURCES, Value::Null).await;
        assert_eq!(status(&pool, "GET", one, ROOT, Value::Null).await, 200);
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn an_object_made_by_hand_is_left_alone(pool: PgPool) {
        let root_dir = folder(&pool, "owned").await;
        sources(&root_dir, "http://file.example");
        let mine = json!({ "name": "Mine", "uid": "metrics", "type": "prometheus", "url": "http://hand.example" });
        root(&pool, "POST", "/api/datasources", mine).await;
        let (code, reply) = crate::tests::call(&pool, "POST", SOURCES, ROOT, None).await;
        assert_eq!(
            (code, reply["problems"].as_array().map(Vec::len)),
            (400, Some(1)),
            "{reply}"
        );
        let kept = root(&pool, "GET", "/api/datasources/uid/metrics", Value::Null).await;
        assert_eq!(kept["url"], "http://hand.example");
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn dashboards_are_loaded_into_their_folder(pool: PgPool) {
        let root_dir = folder(&pool, "boards").await;
        let provider = "apiVersion: 1\nproviders:\n  - name: ops\n    folder: Operations\n    \
                        options:\n      path: json\n";
        std::fs::write(root_dir.join("dashboards/ops.yaml"), provider).unwrap();
        let board = |title: &str| {
            let data = json!({ "id": 99, "uid": "load", "title": title, "panels": [] });
            std::fs::write(root_dir.join("json/load.json"), data.to_string()).unwrap();
        };
        board("Load");
        assert_eq!(status(&pool, "POST", BOARDS, USER, Value::Null).await, 403);
        for _ in 0..2 {
            root(&pool, "POST", BOARDS, Value::Null).await;
        }
        let path = "/api/dashboards/uid/load";
        let found = root(&pool, "GET", path, Value::Null).await;
        assert_eq!(found["dashboard"]["version"], 1);
        assert_eq!(found["meta"]["folderTitle"], "Operations");
        board("Load average");
        root(&pool, "POST", BOARDS, Value::Null).await;
        let found = root(&pool, "GET", path, Value::Null).await;
        assert_eq!(
            (&found["dashboard"]["title"], &found["dashboard"]["version"]),
            (&json!("Load average"), &json!(2))
        );
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[sqlx::test]
    async fn credentials_move_to_a_new_key(pool: PgPool) {
        let body = json!({ "name": "M", "uid": "m", "type": "prometheus", "url": "http://m.example",
            "secureJsonData": { "password": "hidden" } });
        root(&pool, "POST", "/api/datasources", body).await;
        let old = "test-key-test-key-test-key-test-key";
        let new = "next-key-next-key-next-key-next-key";
        assert!(data::rotate_key(&pool, new, old).await.is_err(), "wrong current key");
        assert!(data::rotate_key(&pool, old, "short").await.is_err());
        assert_eq!(data::rotate_key(&pool, old, new).await.unwrap(), 1);
        assert!(data::rotate_key(&pool, old, new).await.is_err());
        assert_eq!(data::rotate_key(&pool, new, old).await.unwrap(), 1);
        let found = root(&pool, "GET", "/api/datasources/uid/m", Value::Null).await;
        assert_eq!(found["secureJsonFields"]["password"], true);
    }
}
