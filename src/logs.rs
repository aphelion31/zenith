//! What the logs pages show first: the fields next to a line and how lines are laid out, for a
//! person or the org, and the labels and columns the org starts from.
//! Dependencies: sqlx, session. Main functions: router, load, save. Side effects: changes the
//! logs_setting table.

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sqlx::PgPool;

use crate::{AppState, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/logs-drilldown", get(mine).put(save_mine))
        .route("/api/logs-drilldown/defaults", get(defaults).put(save_defaults))
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Look {
    /// Labels shown as columns next to each line.
    pub default_fields: Vec<String>,
    #[serde(rename = "prettifyJSON")]
    pub prettify_json: bool,
    pub wrap_log_message: bool,
    /// Whether the person closed the introduction, kept for clients that show one.
    pub intercept_dismissed: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Label {
    pub label: String,
    /// Listed before all others.
    pub values: Vec<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Pair {
    pub key: String,
    pub value: String,
}

/// The columns of lines that carry all of the labels.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Columns {
    pub columns: Vec<String>,
    pub labels: Vec<Pair>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Defaults {
    #[serde(flatten)]
    pub look: Look,
    pub labels: Vec<Label>,
    pub columns: Vec<Columns>,
}

impl Defaults {
    /// The columns for lines with these labels, `None` if the org chose none for them.
    pub fn columns_of(&self, picked: &[(String, String)]) -> Option<&[String]> {
        let carried = |pair: &Pair| {
            picked
                .iter()
                .any(|(key, value)| *key == pair.key && *value == pair.value)
        };
        let record = self
            .columns
            .iter()
            .find(|c| !c.labels.is_empty() && c.labels.iter().all(carried))?;
        Some(&record.columns)
    }
}

/// `account` 0 is the org.
pub async fn load<T: DeserializeOwned>(pool: &PgPool, org_id: i64, account: i64) -> Result<Option<T>, sqlx::Error> {
    let found: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT data FROM logs_setting WHERE org_id = $1 AND account_id = $2")
            .bind(org_id)
            .bind(account)
            .fetch_optional(pool)
            .await?;
    Ok(found.and_then(|data| serde_json::from_value(data).ok()))
}

pub async fn save<T: Serialize + Sync>(pool: &PgPool, org_id: i64, account: i64, new: &T) -> Result<(), Error> {
    let bad = |message| Error::new(StatusCode::BAD_REQUEST, message);
    let data = serde_json::to_value(new).map_err(|_| bad("These settings cannot be stored"))?;
    if data.to_string().len() > 64 * 1024 {
        return Err(bad("These settings are too long"));
    }
    sqlx::query(
        "INSERT INTO logs_setting (org_id, account_id, data) VALUES ($1, $2, $3)
         ON CONFLICT (org_id, account_id) DO UPDATE SET data = excluded.data",
    )
    .bind(org_id)
    .bind(account)
    .bind(data)
    .execute(pool)
    .await?;
    Ok(())
}

/// The defaults of the org, and the look this person chose or else gets from them.
pub async fn of(pool: &PgPool, me: &Session) -> Result<(Look, Defaults), sqlx::Error> {
    let defaults: Defaults = load(pool, me.org_id, 0).await?.unwrap_or_default();
    let own = load(pool, me.org_id, me.account_id).await?;
    Ok((own.unwrap_or_else(|| defaults.look.clone()), defaults))
}

async fn mine(me: Session, State(pool): State<PgPool>) -> Result<Json<Look>, Error> {
    Ok(Json(of(&pool, &me).await?.0))
}

async fn save_mine(me: Session, State(pool): State<PgPool>, Json(new): Json<Look>) -> Result<Json<Look>, Error> {
    save(&pool, me.org_id, me.account_id, &new).await?;
    Ok(Json(new))
}

async fn defaults(me: Session, State(pool): State<PgPool>) -> Result<Json<Defaults>, Error> {
    Ok(Json(of(&pool, &me).await?.1))
}

async fn save_defaults(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Defaults>,
) -> Result<Json<Defaults>, Error> {
    me.require_org_admin()?;
    save(&pool, me.org_id, 0, &new).await?;
    Ok(Json(new))
}
