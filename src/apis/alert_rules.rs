//! Read alerting rule resources for the frontend.
use super::{BAD, NOT_FOUND, within};
use crate::{
    alerting::{rules, versions},
    error::Error,
    session::Session,
};
use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::HashMap;

pub async fn list(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, kind)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let recording = match kind.as_str() {
        "alertrules" => false,
        "recordingrules" => true,
        _ => return Err(NOT_FOUND),
    };
    let mode = match params.get("labelSelector").map(String::as_str).unwrap_or("") {
        "" => "active",
        "grafana.app/get-trash=true" => "trash",
        "grafana.app/get-history=true" => "history",
        _ => return Err(BAD),
    };
    if params.iter().any(|(key, value)| {
        !value.is_empty() && !matches!(key.as_str(), "labelSelector" | "fieldSelector" | "limit" | "pretty")
    }) {
        return Err(BAD);
    }
    let field = params.get("fieldSelector").map(String::as_str).unwrap_or("");
    let history_uid = if mode == "history" {
        Some(
            field
                .strip_prefix("metadata.name=")
                .filter(|uid| !uid.is_empty() && !uid.contains([',', '=']))
                .ok_or(BAD)?,
        )
    } else {
        if !field.is_empty() {
            return Err(BAD);
        }
        None
    };
    if params
        .get("limit")
        .is_some_and(|value| !value.is_empty() && value.parse::<u64>().is_err())
    {
        return Err(BAD);
    }
    // The upstream legacy list may ignore limit and return all items without a continuation token.
    let mut items = Vec::new();
    if mode != "active" {
        let found = if let Some(uid) = history_uid {
            versions::of_rule(me, State(pool), Path(uid.to_owned())).await?.0
        } else {
            json!(versions::readable_deleted(&pool, &me).await?)
        };
        for version in found.as_array().into_iter().flatten() {
            let rule: rules::Rule = serde_json::from_value(version["rule"].clone()).map_err(|_| BAD)?;
            if rule.record.is_some() == recording {
                let interval = version["interval"]
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or(BAD)?;
                let mut item = resource(&namespace, rule, interval);
                if mode == "trash" {
                    item["metadata"]["deletionTimestamp"] = version["at"].clone();
                } else {
                    item["metadata"]["resourceVersion"] = json!(version["id"].to_string());
                }
                items.push(item);
            }
        }
    } else {
        let Json(found) = rules::list(me.clone(), State(pool.clone())).await?;
        for rule in found.into_iter().filter(|rule| rule.record.is_some() == recording) {
            let interval: i32 =
                sqlx::query_scalar("SELECT interval_seconds FROM alert_rule WHERE org_id = $1 AND uid = $2")
                    .bind(me.org_id)
                    .bind(&rule.uid)
                    .fetch_one(&pool)
                    .await?;
            items.push(resource(&namespace, rule, interval));
        }
    }
    Ok(Json(
        json!({"apiVersion":"rules.alerting.grafana.app/v0alpha1", "kind": if recording {"RecordingRuleList"} else {"AlertRuleList"}, "metadata": {}, "items": items}),
    ))
}

pub async fn rule(
    me: Session,
    State(pool): State<PgPool>,
    Path((namespace, kind, uid)): Path<(String, String, String)>,
) -> Result<Json<Value>, Error> {
    within(&me, &namespace)?;
    let Json(rule) = rules::read(me, State(pool.clone()), Path(uid.clone())).await?;
    let recording = rule.record.is_some();
    if (kind == "recordingrules") != recording || !matches!(kind.as_str(), "alertrules" | "recordingrules") {
        return Err(NOT_FOUND);
    }
    let interval: i32 = sqlx::query_scalar("SELECT interval_seconds FROM alert_rule WHERE org_id = $1 AND uid = $2")
        .bind(rule.org_id)
        .bind(&uid)
        .fetch_one(&pool)
        .await?;
    Ok(Json(resource(&namespace, rule, interval)))
}

fn resource(namespace: &str, rule: rules::Rule, interval: i32) -> Value {
    let recording = rule.record.is_some();
    let uid = &rule.uid;
    let mut expressions = serde_json::Map::new();
    for query in &rule.data {
        expressions.insert(query.ref_id.clone(), json!({"model": query.model, "datasourceUID": query.datasource_uid, "queryType": query.query_type, "relativeTimeRange": {"from": format!("{}s", query.relative_time_range.from), "to": format!("{}s", query.relative_time_range.to)}, "source": query.ref_id == rule.result()}));
    }
    let mut spec = json!({"title": rule.title, "paused": rule.is_paused, "trigger": {"interval": format!("{interval}s")}, "labels": rule.labels, "expressions": expressions});
    if let Some(record) = rule.record {
        spec["metric"] = json!(record.metric);
        spec["targetDatasourceUID"] = json!(record.target_datasource_uid);
    } else {
        spec["annotations"] = json!(rule.annotations);
        spec["for"] = json!(rule.pending);
        spec["keepFiringFor"] = json!(rule.keep_firing);
        spec["noDataState"] = json!(rule.no_data_state);
        spec["execErrState"] = json!(rule.exec_err_state);
    }
    json!({"apiVersion":"rules.alerting.grafana.app/v0alpha1", "kind": if recording {"RecordingRule"} else {"AlertRule"}, "metadata": {"name": uid, "namespace": namespace, "annotations": {"grafana.app/folder": rule.folder_uid}, "labels": {"grafana.com/group": rule.rule_group}}, "spec": spec})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::call;

    #[sqlx::test]
    async fn discovery_lists_rule_resources_without_unimplemented_verbs(pool: PgPool) {
        let (status, discovery) = call(&pool, "GET", "/apis", Some("user"), None).await;
        assert_eq!(status, 200);
        let group = discovery["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|group| group["metadata"]["name"] == "rules.alerting.grafana.app")
            .unwrap();
        let resources = group["versions"][0]["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 2);
        assert!(
            resources
                .iter()
                .all(|resource| resource["verbs"] == json!(["get", "list"]))
        );
        let (status, group) = call(&pool, "GET", "/apis/rules.alerting.grafana.app", Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(group["preferredVersion"]["version"], "v0alpha1");
    }

    #[sqlx::test]
    async fn alert_rule_resource_obeys_folder_and_namespace(pool: PgPool) {
        let admin = Some("superadmin");
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders",
                admin,
                Some(json!({"uid":"infra", "title":"Infra"}))
            )
            .await
            .0,
            200
        );
        let rule = json!({"uid":"r", "title":"Disk", "folderUID":"infra", "ruleGroup":"g", "condition":"A", "data":[{"refId":"A"}]});
        assert_eq!(
            call(&pool, "POST", "/api/v1/provisioning/alert-rules", admin, Some(rule))
                .await
                .0,
            201
        );
        let path = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/alertrules/r";
        let (status, body) = call(&pool, "GET", path, Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(body["metadata"]["annotations"]["grafana.app/folder"], "infra");
        assert_eq!(body["metadata"]["labels"]["grafana.com/group"], "g");
        assert_eq!(body["spec"]["expressions"]["A"]["source"], true);
        let list = "/apis/rules.alerting.grafana.app/v0alpha1/namespaces/default/alertrules";
        let (status, body) = call(&pool, "GET", list, Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(body["items"][0]["metadata"]["name"], "r");
        let history = format!("{list}?labelSelector=grafana.app%2Fget-history%3Dtrue&fieldSelector=metadata.name%3Dr");
        let (status, versions) = call(&pool, "GET", &history, Some("user"), None).await;
        assert_eq!(status, 200);
        assert!(versions["items"][0]["metadata"]["resourceVersion"].is_string());
        assert_eq!(
            call(
                &pool,
                "GET",
                &format!("{list}?labelSelector=grafana.app%2Fget-history%3Dtrue"),
                admin,
                None
            )
            .await
            .0,
            400
        );
        let recordings = list.replace("alertrules", "recordingrules");
        assert!(
            call(&pool, "GET", &recordings, admin, None).await.1["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let permissions = json!({"items": []});
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders/infra/permissions",
                admin,
                Some(permissions)
            )
            .await
            .0,
            200
        );
        assert!(
            call(&pool, "GET", list, Some("user"), None).await.1["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(call(&pool, "GET", &history, Some("user"), None).await.0, 404);
        assert_eq!(
            call(&pool, "GET", &format!("{list}?labelSelector=unknown"), admin, None)
                .await
                .0,
            400
        );
        assert_eq!(
            call(&pool, "GET", &list.replace("default", "org-2"), admin, None)
                .await
                .0,
            403
        );
        let (status, exported) = call(
            &pool,
            "GET",
            "/api/ruler/grafana/api/v1/export/rules?format=json&ruleUid=r",
            Some("superadmin"),
            None,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(exported["groups"][0]["rules"][0]["uid"], "r");
        assert_eq!(
            call(&pool, "GET", &path.replace("default", "org-2"), admin, None)
                .await
                .0,
            403
        );
        assert_eq!(
            call(&pool, "GET", &path.replace("alertrules", "recordingrules"), admin, None)
                .await
                .0,
            404
        );
        assert_eq!(
            call(&pool, "DELETE", "/api/v1/provisioning/alert-rules/r", admin, None)
                .await
                .0,
            204
        );
        let trash = format!("{list}?labelSelector=grafana.app%2Fget-trash%3Dtrue&limit=40");
        let (status, hidden) = call(&pool, "GET", &trash, Some("user"), None).await;
        assert_eq!(status, 200);
        assert!(hidden["items"].as_array().unwrap().is_empty());
        let (status, deleted) = call(&pool, "GET", &trash, admin, None).await;
        assert_eq!(status, 200);
        assert_eq!(deleted["items"][0]["metadata"]["name"], "r");
        assert!(deleted["items"][0]["metadata"]["deletionTimestamp"].is_string());
        let permissions = json!({"items": [{"role":"Viewer", "permission":1}]});
        assert_eq!(
            call(
                &pool,
                "POST",
                "/api/folders/infra/permissions",
                admin,
                Some(permissions)
            )
            .await
            .0,
            200
        );
        let (status, visible) = call(&pool, "GET", &trash, Some("user"), None).await;
        assert_eq!(status, 200);
        assert_eq!(visible["items"][0]["metadata"]["name"], "r");
    }
}
