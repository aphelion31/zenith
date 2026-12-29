//! Downloads the alerting configuration as a provisioning file (YAML or JSON) or as Terraform HCL.

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::{contact_points::Row as ContactRow, policies, rules};
use crate::{AppState, data::Key, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/provisioning/alert-rules/export", get(all_rules))
        .route("/api/ruler/grafana/api/v1/export/rules", get(all_rules))
        .route("/api/v1/provisioning/alert-rules/{uid}/export", get(one_rule))
        .route(
            "/api/v1/provisioning/folder/{folder}/rule-groups/{group}/export",
            get(one_group),
        )
        .route("/api/v1/provisioning/contact-points/export", get(contact_points))
        .route("/api/v1/provisioning/mute-timings/export", get(all_timings))
        .route("/api/v1/provisioning/mute-timings/{name}/export", get(one_timing))
        .route("/api/v1/provisioning/policies/export", get(policy))
        // The export drawers of the frontend end these four with a slash.
        .route("/api/v1/provisioning/contact-points/export/", get(contact_points))
        .route("/api/v1/provisioning/mute-timings/export/", get(all_timings))
        .route("/api/v1/provisioning/mute-timings/{name}/export/", get(one_timing))
        .route("/api/v1/provisioning/policies/export/", get(policy))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Options {
    #[serde(default)]
    format: String,
    #[serde(default)]
    download: bool,
    #[serde(default)]
    decrypt: bool,
    name: Option<String>,
    group: Option<String>,
    rule_uid: Option<String>,
    /// The named policy tree to export, in place of the default one.
    route_name: Option<String>,
}

/// The sections of one file. A section is left out when it is empty.
#[derive(Default)]
struct File {
    groups: Vec<Value>,
    contact_points: Vec<Value>,
    policies: Vec<Value>,
    mute_times: Vec<Value>,
}

impl File {
    fn reply(self, options: &Options) -> Result<Response, Error> {
        let (kind, extension) = match options.format.as_str() {
            "" | "yaml" => ("application/yaml", "yaml"),
            "json" => ("application/json", "json"),
            "hcl" => ("text/hcl", "tf"),
            _ => return Err(Error::new(StatusCode::BAD_REQUEST, "The format is yaml, json or hcl")),
        };
        let body = if extension == "tf" {
            hcl::file(&self)
        } else {
            let mut file = json!({ "apiVersion": 1 });
            for (name, mut items) in [
                ("groups", self.groups),
                ("contactPoints", self.contact_points),
                ("policies", self.policies),
                ("muteTimes", self.mute_times),
            ] {
                if !items.is_empty() {
                    // Only Terraform names a folder by uid, the file format uses its title.
                    for item in &mut items {
                        item.as_object_mut().map(|item| item.remove("folderUid"));
                    }
                    file[name] = Value::Array(items);
                }
            }
            if extension == "json" {
                file.to_string()
            } else {
                serde_yaml_ng::to_string(&file)
                    .map_err(|_| Error::new(StatusCode::INTERNAL_SERVER_ERROR, "The file could not be written"))?
            }
        };
        let mut response = ([(header::CONTENT_TYPE, kind)], body).into_response();
        if options.download {
            let name = format!("attachment; filename=\"export.{extension}\"");
            if let Ok(value) = name.parse() {
                response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
            }
        }
        Ok(response)
    }
}

#[derive(sqlx::FromRow)]
struct RuleRow {
    uid: String,
    spec: sqlx::types::Json<rules::Rule>,
    interval_seconds: i32,
    folder: String,
}

/// The rules the caller may see, narrowed to a folder, a group or one rule, as file groups.
async fn groups(
    pool: &PgPool,
    me: &Session,
    folders: &[String],
    group: Option<&str>,
    uid: Option<&str>,
) -> Result<Vec<Value>, Error> {
    let rows: Vec<RuleRow> = sqlx::query_as(
        "SELECT r.uid, r.spec, r.interval_seconds, f.title AS folder
         FROM alert_rule r JOIN folder f ON f.org_id = r.org_id AND f.uid = r.folder_uid
         WHERE r.org_id = $1 AND may_rules(f.id, $2, $3, 'alert.rules:read')
           AND (cardinality($4::text[]) = 0 OR r.folder_uid = ANY($4))
           AND ($5::text IS NULL OR r.rule_group = $5)
           AND ($6::text IS NULL OR r.uid = $6)
         ORDER BY r.folder_uid, r.rule_group, r.position, r.title",
    )
    .bind(me.org_id)
    .bind(me.account_id)
    .bind(&me.org_role)
    .bind(folders)
    .bind(group)
    .bind(uid)
    .fetch_all(pool)
    .await?;

    let mut found: Vec<Value> = Vec::new();
    for row in rows {
        let rule = rules::from_row(me.org_id, (row.uid, row.spec));
        let (name, folder_uid) = (rule.rule_group.clone(), rule.folder_uid.clone());
        let rule = exported(&rule);
        match found.last_mut() {
            Some(last) if last["name"] == name.as_str() && last["folderUid"] == folder_uid.as_str() => {
                if let Some(rules) = last["rules"].as_array_mut() {
                    rules.push(rule);
                }
            }
            _ => found.push(json!({
                "orgId": me.org_id,
                "name": name,
                "folder": row.folder,
                "folderUid": folder_uid,
                "interval": format!("{}s", row.interval_seconds),
                "rules": [rule],
            })),
        }
    }
    Ok(found)
}

/// A rule as the file format spells it: what the group already says is left out.
fn exported(rule: &rules::Rule) -> Value {
    let mut out = json!(rule);
    if let Some(fields) = out.as_object_mut() {
        for name in ["orgID", "folderUID", "ruleGroup"] {
            fields.remove(name);
        }
        if let Some(keep) = fields.remove("keep_firing_for")
            && keep != ""
        {
            fields.insert("keepFiringFor".into(), keep);
        }
        if let Some(count) = fields.remove("missingSeriesEvalsToResolve") {
            fields.insert("missing_series_evals_to_resolve".into(), count);
        }
        let noted = |name: &str| rule.annotations.get(name).filter(|value| !value.is_empty());
        if let Some(uid) = noted("__dashboardUid__") {
            fields.insert("dashboardUid".into(), json!(uid));
        }
        if let Some(panel) = noted("__panelId__").and_then(|id| id.parse::<i64>().ok()) {
            fields.insert("panelId".into(), json!(panel));
        }
        if let Some(record) = &rule.record {
            let record = json!({ "metric": record.metric, "from": record.from,
                "targetDatasourceUid": record.target_datasource_uid });
            fields.insert("record".into(), record);
        }
        fields.retain(|_, value| value.as_object().is_none_or(|map| !map.is_empty()));
    }
    out
}

/// The file of the rules of one group, which are not saved like this.
pub fn unsaved(rules: &[rules::Rule], folder: &str, interval: i32, format: &str) -> Result<Response, Error> {
    let first = rules
        .first()
        .ok_or(Error::new(StatusCode::NOT_FOUND, "No alert rule to export"))?;
    let group = json!({
        "orgId": 1,
        "name": first.rule_group,
        "folder": folder,
        "folderUid": first.folder_uid,
        "interval": format!("{interval}s"),
        "rules": rules.iter().map(exported).collect::<Vec<_>>(),
    });
    let options = parse(&[("format".into(), format.into()), ("download".into(), "true".into())])?;
    found(vec![group])?.reply(&options)
}

fn found(groups: Vec<Value>) -> Result<File, Error> {
    if groups.is_empty() {
        return Err(Error::new(StatusCode::NOT_FOUND, "No alert rule to export"));
    }
    Ok(File {
        groups,
        ..File::default()
    })
}

async fn all_rules(
    me: Session,
    State(pool): State<PgPool>,
    // `folderUid` may be given more than once, which `Options` cannot hold.
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Response, Error> {
    let (chosen, options): (Vec<_>, Vec<_>) = pairs.into_iter().partition(|(name, _)| name == "folderUid");
    let folders: Vec<String> = chosen.into_iter().map(|(_, uid)| uid).collect();
    let options = parse(&options)?;
    let group = options.group.as_deref();
    let uid = options.rule_uid.as_deref();
    if uid.is_some() && (group.is_some() || !folders.is_empty()) {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            "ruleUid cannot be combined with folderUid or group",
        ));
    }
    if group.is_some() && folders.len() != 1 {
        return Err(Error::new(StatusCode::BAD_REQUEST, "group needs exactly one folderUid"));
    }
    for folder in &folders {
        rules::require_folder(&pool, &me, folder, rules::Verb::Read).await?;
    }
    let groups = groups(&pool, &me, &folders, group, uid).await?;
    let file = if folders.is_empty() && uid.is_none() {
        File {
            groups,
            ..File::default()
        }
    } else {
        found(groups)?
    };
    file.reply(&options)
}

fn parse(pairs: &[(String, String)]) -> Result<Options, Error> {
    let fields: Map<String, Value> = pairs
        .iter()
        .map(|(name, value)| {
            let value = match (name.as_str(), value.parse::<bool>()) {
                ("download" | "decrypt", Ok(flag)) => json!(flag),
                _ => json!(value),
            };
            (name.clone(), value)
        })
        .collect();
    serde_json::from_value(Value::Object(fields))
        .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "download and decrypt are true or false"))
}

async fn one_rule(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Query(options): Query<Options>,
) -> Result<Response, Error> {
    found(groups(&pool, &me, &[], None, Some(&uid)).await?)?.reply(&options)
}

async fn one_group(
    me: Session,
    State(pool): State<PgPool>,
    Path((folder, group)): Path<(String, String)>,
    Query(options): Query<Options>,
) -> Result<Response, Error> {
    rules::require_folder(&pool, &me, &folder, rules::Verb::Read).await?;
    found(groups(&pool, &me, &[folder], Some(&group), None).await?)?.reply(&options)
}

/// Credentials are redacted. Only an Admin may ask for them in clear text.
async fn contact_points(
    me: Session,
    State(pool): State<PgPool>,
    Query(options): Query<Options>,
) -> Result<Response, Error> {
    if options.decrypt {
        me.require_org_admin()?;
    }
    let rows: Vec<ContactRow> = sqlx::query_as(
        "SELECT uid, name, kind, settings, secrets, disable_resolve FROM contact_point
         WHERE org_id = $1 AND ($2::text IS NULL OR name = $2) ORDER BY name, id",
    )
    .bind(me.org_id)
    .bind(&options.name)
    .fetch_all(&pool)
    .await?;
    let key = Key::from_env();
    let mut points: Vec<Value> = Vec::new();
    for row in rows {
        let mut settings = row.all_settings(&key, me.org_id)?;
        if !options.decrypt {
            let secrets = row.secrets(&key, me.org_id)?.into_keys();
            for name in secrets.filter(|name| !name.ends_with(crate::secure::MARK)) {
                settings.insert(name, json!("[REDACTED]"));
            }
        }
        let receiver = json!({
            "uid": row.uid,
            "type": row.kind,
            "settings": settings,
            "disableResolveMessage": row.disable_resolve,
        });
        match points.last_mut() {
            Some(last) if last["name"] == row.name.as_str() => {
                if let Some(receivers) = last["receivers"].as_array_mut() {
                    receivers.push(receiver);
                }
            }
            _ => points.push(json!({ "orgId": me.org_id, "name": row.name, "receivers": [receiver] })),
        }
    }
    File {
        contact_points: points,
        ..File::default()
    }
    .reply(&options)
}

async fn timings(pool: &PgPool, org_id: i64, name: Option<&str>) -> Result<Vec<Value>, Error> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT name, intervals FROM mute_timing
         WHERE org_id = $1 AND ($2::text IS NULL OR name = $2) ORDER BY name",
    )
    .bind(org_id)
    .bind(name)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, intervals)| json!({ "orgId": org_id, "name": name, "time_intervals": intervals }))
        .collect())
}

async fn all_timings(
    me: Session,
    State(pool): State<PgPool>,
    Query(options): Query<Options>,
) -> Result<Response, Error> {
    File {
        mute_times: timings(&pool, me.org_id, None).await?,
        ..File::default()
    }
    .reply(&options)
}

async fn one_timing(
    me: Session,
    State(pool): State<PgPool>,
    Path(name): Path<String>,
    Query(options): Query<Options>,
) -> Result<Response, Error> {
    let mute_times = timings(&pool, me.org_id, Some(&name)).await?;
    if mute_times.is_empty() {
        return Err(Error::new(StatusCode::NOT_FOUND, "No mute timing with this name"));
    }
    File {
        mute_times,
        ..File::default()
    }
    .reply(&options)
}

async fn policy(me: Session, State(pool): State<PgPool>, Query(options): Query<Options>) -> Result<Response, Error> {
    let mut tree = match options.route_name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => {
            let named = policies::named(&pool, me.org_id).await?;
            let found = named.into_iter().find(|(own, _)| own == name);
            let (_, tree) = found.ok_or(Error::new(StatusCode::NOT_FOUND, "No policy tree of this name"))?;
            json!(tree)
        }
        None => json!(policies::load(&pool, me.org_id).await?),
    };
    tree["orgId"] = json!(me.org_id);
    File {
        policies: vec![tree],
        ..File::default()
    }
    .reply(&options)
}

mod hcl;
#[cfg(test)]
mod tests;
