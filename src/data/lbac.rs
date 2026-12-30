//! Label rules per team: which label selectors the members of a team may see of one data source.
//! The gateway in front of the source (Mimir, Loki or Tempo with access control) reads them from the
//! `X-Prom-Label-Policy` header and filters its answers.
//!
//! Every request of a data source leaves through `http::dispatch`, which calls `apply`. A source
//! with rules answers a signed-in person, limited, and the alert and report schedulers, in full.
//! Every other request without a person, such as a public dashboard, is refused. So that nobody
//! widens their view through a scheduler, people the rules limit may not save what it runs.

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use reqwest::{
    Method, Request,
    header::{HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{DataSource, caller, find_uid, http, need};
use crate::{AppState, error::Error, session::Session};

const HEADER: HeaderName = HeaderName::from_static("x-prom-label-policy");
const TENANT: &str = "x-scope-orgid";
const MAX_TEAMS: usize = 200;
const MAX_RULES: usize = 20;
const MAX_LENGTH: usize = 1000;

/// The kinds whose gateways read the header.
pub(crate) fn enforceable(kind: &str) -> bool {
    matches!(kind, "prometheus" | "loki" | "tempo")
}

pub(super) fn ruled(source: &DataSource) -> bool {
    source.label_rules.as_object().is_none_or(|rules| !rules.is_empty())
}

fn stored(source: &DataSource) -> Result<BTreeMap<String, Vec<String>>, serde_json::Error> {
    serde_json::from_value(source.label_rules.clone())
}

/// Works out what the person of this request may see. A source that nobody is looked up for keeps
/// `selectors` empty-handed, and `apply` then refuses it.
pub(super) async fn resolve(pool: &PgPool, source: &mut DataSource) -> Result<(), sqlx::Error> {
    if !ruled(source) {
        return Ok(());
    }
    if caller().server {
        source.selectors = Some(Vec::new());
        return Ok(());
    }
    let (Some(account), Ok(mut rules)) = (caller().account.get().copied(), stored(source)) else {
        return Ok(());
    };
    let teams: Vec<String> =
        sqlx::query_scalar("SELECT team_id::text FROM team_member WHERE org_id = $1 AND account_id = $2")
            .bind(source.org_id)
            .bind(account)
            .fetch_all(pool)
            .await?;
    let mut selectors: Vec<String> = teams.iter().filter_map(|team| rules.remove(team)).flatten().collect();
    selectors.sort();
    selectors.dedup();
    source.selectors = Some(selectors);
    Ok(())
}

/// Refuses an account that label rules limit on one of these sources, or on the Prometheus source a
/// Tempo one of them names: an alert rule that reads it later reads everything.
pub(crate) async fn require_unlimited(pool: &PgPool, me: &Session, uids: &[&str]) -> Result<(), Error> {
    let name: Option<String> = sqlx::query_scalar(
        "SELECT s.name FROM data_source s WHERE s.org_id = $1
         AND (s.uid = ANY($2) OR s.uid IN (SELECT json_data->'serviceMap'->>'datasourceUid' FROM data_source
             WHERE org_id = $1 AND uid = ANY($2)))
         AND EXISTS (SELECT 1 FROM team_member m
             WHERE m.org_id = s.org_id AND m.account_id = $3 AND s.label_rules ? m.team_id::text)
         ORDER BY s.name LIMIT 1",
    )
    .bind(me.org_id)
    .bind(uids)
    .bind(me.account_id)
    .fetch_optional(pool)
    .await?;
    match name {
        Some(name) => Err(Error::owned(
            StatusCode::FORBIDDEN,
            format!("Label rules limit what you see of {name}, so you may not save a rule that reads it"),
        )),
        None => Ok(()),
    }
}

/// A scheduled report mails what its dashboards hold, read in full. Someone limited on any source
/// may not change a mailed dashboard, or a library element or shared variable that one uses.
pub(crate) async fn require_unlimited_mailed(pool: &PgPool, me: &Session, uid: &str) -> Result<(), Error> {
    let refused: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM data_source s JOIN team_member m ON m.org_id = s.org_id
                 AND s.label_rules ? m.team_id::text
             WHERE s.org_id = $1 AND m.account_id = $2)
         AND EXISTS (SELECT 1 FROM report r
             CROSS JOIN LATERAL jsonb_array_elements(r.spec -> 'dashboards') item
             JOIN dashboard d ON d.org_id = r.org_id AND d.uid = item -> 'dashboard' ->> 'uid'
             WHERE r.org_id = $1 AND (d.uid = $3 OR strpos(d.data::text, '\"' || $3 || '\"') > 0))",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(uid)
    .fetch_one(pool)
    .await?;
    if refused {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "A report mails this and label rules limit what you see, so you may not change it",
        ));
    }
    Ok(())
}

/// Puts the rules of the person on a request that is about to leave, or refuses it.
pub(super) fn apply(source: &DataSource, request: &mut Request) -> Result<(), String> {
    if !ruled(source) {
        return Ok(());
    }
    let Some(selectors) = &source.selectors else {
        return Err("This data source has label rules, so it only answers a signed-in person".into());
    };
    // As upstream: someone none of whose teams has a rule is not limited.
    if selectors.is_empty() {
        return Ok(());
    }
    if !enforceable(&source.kind) {
        return Err("This kind of data source cannot enforce label rules".into());
    }
    if !reads(source, request) {
        return Err("Label rules apply to you, so only queries are passed to this data source".into());
    }
    let tenant = tenant(source, request)
        .ok_or("Label rules need one tenant: a basic auth user or a single X-Scope-OrgID header on the data source")?;
    let headers = request.headers_mut();
    // Whatever was set under this name is dropped, only ours go out.
    headers.remove(HEADER);
    for selector in selectors {
        let value = format!("{tenant}:{}", http::url_part(selector));
        let value = HeaderValue::from_str(&value).map_err(|_| "A label rule cannot be sent as a header")?;
        headers.append(HEADER, value);
    }
    Ok(())
}

/// The tenant the policy is written for, the one the gateway will read the request as.
fn tenant(source: &DataSource, request: &Request) -> Option<String> {
    let mut named = request.headers().get_all(TENANT).iter();
    let tenant = match (named.next(), named.next()) {
        (Some(one), None) => one.to_str().ok()?.to_owned(),
        (None, _) if source.basic_auth => source.basic_auth_user.clone(),
        _ => return None,
    };
    let single = !tenant.is_empty() && !tenant.contains([':', '|', ',']);
    single.then_some(tenant)
}

/// Whether a request only reads what the gateway filters. Everything else, such as writing samples
/// or listing and changing rules, would get around the rules.
fn reads(source: &DataSource, request: &Request) -> bool {
    let base = reqwest::Url::parse(&source.url).ok();
    let base = base.as_ref().map_or("", |url| url.path().trim_end_matches('/'));
    let Some(path) = request.url().path().strip_prefix(base) else {
        return false;
    };
    // `*` stands for one segment, which may not hide another one behind an encoded slash.
    let is = |pattern: &str| {
        let mut parts = path.trim_start_matches('/').split('/');
        let same = pattern.split('/').all(|want| {
            parts.next().is_some_and(|part| {
                if want == "*" {
                    !part.is_empty() && !part.contains('%')
                } else {
                    part == want
                }
            })
        });
        same && parts.next().is_none()
    };
    let paths: &[&str] = match source.kind.as_str() {
        "prometheus" => &[
            "api/v1/query",
            "api/v1/query_range",
            "api/v1/query_exemplars",
            "api/v1/series",
            "api/v1/labels",
            "api/v1/label/*/values",
            "api/v1/metadata",
            "api/v1/status/buildinfo",
        ],
        "loki" => &[
            "loki/api/v1/query",
            "loki/api/v1/query_range",
            "loki/api/v1/series",
            "loki/api/v1/labels",
            "loki/api/v1/label",
            "loki/api/v1/label/*/values",
            "loki/api/v1/index/stats",
            "loki/api/v1/index/volume",
            "loki/api/v1/index/volume_range",
            "loki/api/v1/patterns",
            "loki/api/v1/detected_fields",
            "loki/api/v1/detected_labels",
        ],
        "tempo" => &[
            "api/echo",
            "api/search",
            "api/search/tags",
            "api/search/tag/*/values",
            "api/v2/search/tags",
            "api/v2/search/tag/*/values",
            "api/traces/*",
            "api/v2/traces/*",
            "api/v2/trace/*",
            "api/metrics/query",
            "api/metrics/query_range",
        ],
        _ => &[],
    };
    matches!(*request.method(), Method::GET | Method::POST) && paths.iter().any(|path| is(path))
}

/// `{name="value", other=~"a|b"}`. Tempo rules name resource attributes.
fn selector(kind: &str, text: &str) -> bool {
    let Some(mut rest) = text.trim().strip_prefix('{').and_then(|t| t.strip_suffix('}')) else {
        return false;
    };
    loop {
        rest = rest.trim_start();
        let tempo = kind == "tempo";
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || (tempo && matches!(c, '.' | '-'))))
            .unwrap_or(rest.len());
        let (name, after) = rest.split_at(end);
        let named = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
        if !named || (tempo && !name.starts_with("resource.")) {
            return false;
        }
        let after = after.trim_start();
        let Some(after) = ["=~", "!~", "!=", "="].iter().find_map(|op| after.strip_prefix(op)) else {
            return false;
        };
        let Some(value) = after.trim_start().strip_prefix('"') else {
            return false;
        };
        let mut escaped = false;
        let close = value.char_indices().find(|&(_, c)| {
            let closes = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            closes
        });
        let Some((close, _)) = close else {
            return false;
        };
        rest = value[close + 1..].trim_start();
        if rest.is_empty() {
            return true;
        }
        match rest.strip_prefix(',') {
            Some(more) => rest = more,
            None => return false,
        }
    }
}

/// One team and its selectors, as the API spells it.
#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct TeamRules {
    #[serde(alias = "teamUId")]
    pub team_uid: String,
    pub team_id: String,
    pub rules: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct Update {
    pub rules: Vec<TeamRules>,
}

pub fn router() -> Router<AppState> {
    Router::new().route("/api/datasources/uid/{uid}/lbac/teams", get(read).put(write))
}

/// The rules of the teams that still exist.
async fn listed(pool: &PgPool, source: &DataSource) -> Result<Vec<TeamRules>, Error> {
    let teams: Vec<String> = sqlx::query_scalar("SELECT id::text FROM team WHERE org_id = $1 ORDER BY id")
        .bind(source.org_id)
        .fetch_all(pool)
        .await?;
    let mut rules = stored(source).map_err(|_| {
        Error::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The stored label rules cannot be read",
        )
    })?;
    Ok(teams
        .into_iter()
        .filter_map(|team| {
            Some(TeamRules {
                rules: rules.remove(&team)?,
                team_uid: team.clone(),
                team_id: team,
            })
        })
        .collect())
}

pub(crate) async fn read(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
) -> Result<Json<Value>, Error> {
    let source = find_uid(&pool, me.org_id, &uid).await?;
    need(&pool, &me, &source, 4).await?;
    Ok(Json(json!({ "rules": listed(&pool, &source).await? })))
}

/// Replaces all rules of the source. Changing them takes the Admin permission on it.
pub(crate) async fn write(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(update): Json<Update>,
) -> Result<Json<Value>, Error> {
    let source = find_uid(&pool, me.org_id, &uid).await?;
    need(&pool, &me, &source, 4).await?;
    let rules = checked(&pool, &source, update.rules).await?;
    sqlx::query("UPDATE data_source SET label_rules = $3 WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(source.id)
        .bind(json!(rules))
        .execute(&pool)
        .await?;
    let source = find_uid(&pool, me.org_id, &uid).await?;
    Ok(Json(json!({
        "id": source.id,
        "uid": source.uid,
        "name": source.name,
        "message": "Label rules saved",
        "rules": listed(&pool, &source).await?,
    })))
}

fn refused(message: impl Into<String>) -> Error {
    Error::owned(StatusCode::BAD_REQUEST, message.into())
}

async fn checked(
    pool: &PgPool,
    source: &DataSource,
    teams: Vec<TeamRules>,
) -> Result<BTreeMap<String, Vec<String>>, Error> {
    let mut out = BTreeMap::new();
    if teams.len() > MAX_TEAMS {
        return Err(refused("Too many teams in one set of label rules"));
    }
    for team in teams {
        let id = match (team.team_uid.as_str(), team.team_id.as_str()) {
            (uid, "") => uid,
            ("", id) => id,
            (uid, id) if uid == id => uid,
            _ => return Err(refused("teamUid and teamId name different teams")),
        };
        let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM team WHERE org_id = $1 AND id::text = $2)")
            .bind(source.org_id)
            .bind(id)
            .fetch_one(pool)
            .await?;
        if !known {
            return Err(refused("A label rule names a team that does not exist"));
        }
        let rules: Vec<String> = team
            .rules
            .iter()
            .map(|rule| rule.trim().to_owned())
            .filter(|rule| !rule.is_empty())
            .collect();
        if rules.len() > MAX_RULES || rules.iter().any(|rule| rule.len() > MAX_LENGTH) {
            return Err(refused(format!(
                "A team has at most {MAX_RULES} label rules of {MAX_LENGTH} bytes each"
            )));
        }
        if let Some(wrong) = rules.iter().find(|rule| !selector(&source.kind, rule)) {
            let wanted = match source.kind.as_str() {
                "tempo" => r#"{resource.env="prod"}"#,
                _ => r#"{namespace="prod"}"#,
            };
            return Err(refused(format!("{wrong} is not a selector, write it like {wanted}")));
        }
        if !rules.is_empty() && out.insert(id.to_owned(), rules).is_some() {
            return Err(refused("A team is listed twice"));
        }
    }
    if !out.is_empty() {
        if !enforceable(&source.kind) {
            return Err(refused(format!(
                "A {} data source cannot enforce label rules, only Prometheus, Loki and Tempo can",
                source.kind
            )));
        }
        let tenant = (source.basic_auth && !source.basic_auth_user.is_empty())
            || source.json_data.as_object().into_iter().flatten().any(|(key, name)| {
                key.starts_with("httpHeaderName") && name.as_str().is_some_and(|name| name.eq_ignore_ascii_case(TENANT))
            });
        if !tenant {
            return Err(refused(
                "Label rules need a tenant: set a basic auth user or an X-Scope-OrgID header on the data source",
            ));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod unit {
    use super::selector;

    #[test]
    fn selectors_are_checked() {
        for good in [r#"{namespace="dev"}"#, r#"{ a=~"x|y", b!="}\"," , c!~"" }"#] {
            assert!(selector("loki", good), "{good}");
        }
        for bad in [
            "",
            "{}",
            r#"namespace="dev""#,
            r#"{a="x"} or {b="y"}"#,
            r#"{a="x",}"#,
            r#"{a="x\"}"#,
            r#"{1a="x"}"#,
            r#"{resource.env="x"}"#,
        ] {
            assert!(!selector("prometheus", bad), "{bad}");
        }
        assert!(selector("tempo", r#"{ resource.service.name="a" }"#));
        assert!(!selector("tempo", r#"{ span.name="a" }"#));
    }
}
