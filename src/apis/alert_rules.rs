//! Read alerting rule resources for the frontend.
use super::{NOT_FOUND, within};
use crate::{alerting::rules, error::Error, session::Session};
use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};
use sqlx::PgPool;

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
    Ok(Json(
        json!({"apiVersion":"rules.alerting.grafana.app/v0alpha1", "kind": if recording {"RecordingRule"} else {"AlertRule"}, "metadata": {"name": uid, "namespace": namespace, "annotations": {"grafana.app/folder": rule.folder_uid}, "labels": {"grafana.com/group": rule.rule_group}}, "spec": spec}),
    ))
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
        assert!(resources.iter().all(|resource| resource["verbs"] == json!(["get"])));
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
        let (status, exported) = call(
            &pool,
            "GET",
            "/api/ruler/grafana/api/v1/export/rules?format=json&ruleUid=r",
            Some("user"),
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
    }
}
