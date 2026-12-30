//! Data source pages through the full router, forms posted as a browser without script does.

use std::collections::HashMap;

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::{TYPES, boxes, extra_of, extras, settings};
use crate::{AppState, sso, tests::call};

const ADMIN: Option<&str> = Some("superadmin");

/// GET, or POST of a form when `form` is given. Returns status, `location` and body.
async fn send(pool: &PgPool, role: &str, path: &str, form: Option<&str>) -> (u16, String, String) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = sso::tests::claims(role, now + 60);
    claims["email"] = json!(format!("{role}@example.com"));
    let mut req = Request::builder()
        .uri(path)
        .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims));
    if form.is_some() {
        req = req
            .method("POST")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let req = req.body(Body::from(form.unwrap_or_default().to_owned())).unwrap();
    let res = crate::app(state).oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let location = res
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned());
    let body = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (
        status,
        location.unwrap_or_default(),
        String::from_utf8_lossy(&body).into_owned(),
    )
}

async fn stored(pool: &PgPool) -> Value {
    call(pool, "GET", "/api/datasources", ADMIN, None).await.1[0].clone()
}

#[sqlx::test]
async fn a_source_is_added_changed_and_removed_with_plain_forms(pool: PgPool) {
    let (status, _, html) = send(&pool, "superadmin", "/sources", None).await;
    assert!(status == 200 && html.contains("No sources yet") && html.contains("href=\"/sources/new\""));
    let (_, _, html) = send(&pool, "superadmin", "/sources/new", None).await;
    assert!(html.contains("href=\"/sources/new/prometheus\"") && html.contains("href=\"/sources/new/mysql\""));
    let (_, _, html) = send(&pool, "superadmin", "/sources/new/postgres", None).await;
    assert!(html.contains("name=\"database\"") && html.contains("name=\"sslmode\""));
    assert!(!html.contains("name=\"basic_auth\""));

    let form = "name=%3Cb%3E&url=http%3A%2F%2Fprom.invalid%3A9090&default=on&basic_auth=on&basic_user=ro\
                &basic_password=s3cret&header_name1=X-Scope&header_value1=tenant&x_timeInterval=30s&action=save";
    let (status, location, _) = send(&pool, "superadmin", "/sources/new/prometheus", Some(form)).await;
    let saved = stored(&pool).await;
    let edit = format!("/sources/edit/{}", saved["uid"].as_str().unwrap());
    assert_eq!((status, location), (303, format!("{edit}?saved=1")));
    assert_eq!(
        saved["jsonData"],
        json!({ "httpHeaderName1": "X-Scope", "timeInterval": "30s" })
    );

    let (_, _, html) = send(&pool, "superadmin", &edit, None).await;
    assert!(!html.contains("s3cret") && !html.contains("value=\"tenant\"") && !html.contains("<b>"));
    assert!(html.contains("Stored, leave empty to keep it") && html.contains("name=\"header_name2\""));

    // Empty password boxes keep the secrets, an emptied header name removes that header.
    let form = "name=Prom&url=http%3A%2F%2Fprom.invalid%3A9090&basic_auth=on&basic_user=ro&basic_password=\
                &header_name1=&header_value1=&x_timeInterval=&version=1&action=save";
    let (status, _, html) = send(&pool, "superadmin", &edit, Some(form)).await;
    assert_eq!(status, 303, "{html}");
    let saved = stored(&pool).await;
    assert_eq!(saved["secureJsonFields"], json!({ "basicAuthPassword": true }));
    assert_eq!(saved["jsonData"], json!({}));

    // Moving to another server asks for the stored password again.
    let moved = "name=Prom&url=http%3A%2F%2Fother.invalid&basic_auth=on&version=2&action=save";
    let (status, _, html) = send(&pool, "superadmin", &edit, Some(moved)).await;
    assert!(status == 400 && html.contains("Enter the credentials again"), "{html}");

    // A stale form is refused and keeps what was typed.
    let (status, _, html) = send(&pool, "superadmin", &edit, Some(form)).await;
    assert!(status == 409 && html.contains("changed by someone else"));

    let (status, _, _) = send(&pool, "superadmin", &edit, Some("action=delete")).await;
    assert_eq!(status, 400);
    let (status, location, _) = send(&pool, "superadmin", &edit, Some("action=delete&confirm=on")).await;
    assert_eq!((status, location.as_str()), (303, "/sources"));
    assert_eq!(stored(&pool).await, Value::Null);
}

#[sqlx::test]
async fn save_and_test_says_what_the_source_answered(pool: PgPool) {
    let (_, location, _) = send(
        &pool,
        "superadmin",
        "/sources/new/testdata",
        Some("name=Demo&action=test"),
    )
    .await;
    let (_, _, html) = send(&pool, "superadmin", &location, None).await;
    assert!(location.ends_with("?test=1") && html.contains("Connected, the source answered"));
}

#[sqlx::test]
async fn viewers_read_but_cannot_change_sources(pool: PgPool) {
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let (_, _, html) = send(&pool, "user", "/sources", None).await;
    assert!(html.contains("Demo") && !html.contains("/sources/new"));
    let (_, _, html) = send(&pool, "user", "/sources/edit/demo", None).await;
    assert!(html.contains("<fieldset class=\"stack\" disabled") && !html.contains("value=\"delete\""));
    for (path, form) in [
        ("/sources/new", None),
        ("/sources/new/testdata", Some("name=x")),
        ("/sources/edit/demo", Some("action=delete&confirm=on")),
    ] {
        assert_eq!(send(&pool, "user", path, form).await.0, 403, "{path}");
    }
    let form = "source=demo&target=demo&type=query&label=L&field=f&query=1&action=add";
    assert_eq!(send(&pool, "user", "/sources/correlations", Some(form)).await.0, 403);
    assert_eq!(send(&pool, "user", "/sources/edit/nope", None).await.0, 404);
}

#[sqlx::test]
async fn correlations_are_added_changed_and_removed(pool: PgPool) {
    for (uid, kind) in [("demo", "testdata"), ("db", "mysql")] {
        let body = json!({ "name": uid, "uid": uid, "type": kind });
        assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    }
    let form = "source=demo&target=db&type=query&label=%3Ci%3EOrders&field=id&query=SELECT+1&action=add";
    let (status, _, html) = send(&pool, "superadmin", "/sources/correlations", Some(form)).await;
    assert_eq!(status, 303, "{html}");
    let path = "/api/datasources/correlations";
    let link = call(&pool, "GET", path, ADMIN, None).await.1["correlations"][0].clone();
    assert_eq!(
        link["config"],
        json!({ "field": "id", "target": { "rawSql": "SELECT 1" } })
    );
    let (_, _, html) = send(&pool, "user", "/sources/correlations", None).await;
    assert!(html.contains("SELECT 1") && !html.contains("<i>") && !html.contains("value=\"delete\""));

    let uid = link["uid"].as_str().unwrap();
    let form =
        format!("source=demo&uid={uid}&target_uid=db&type=query&label=Orders&field=id&query=SELECT+2&action=save");
    assert_eq!(
        send(&pool, "superadmin", "/sources/correlations", Some(&form)).await.0,
        303
    );
    let link = call(&pool, "GET", path, ADMIN, None).await.1["correlations"][0].clone();
    assert_eq!(link["config"]["target"]["rawSql"], "SELECT 2");

    // What the form does not show of a target stays.
    let one = format!("/api/datasources/uid/demo/correlations/{uid}");
    let more = json!({ "config": { "target": { "rawSql": "SELECT 2", "format": "table" } } });
    assert_eq!(call(&pool, "PATCH", &one, ADMIN, Some(more)).await.0, 200);
    assert_eq!(
        send(&pool, "superadmin", "/sources/correlations", Some(&form)).await.0,
        303
    );
    let link = call(&pool, "GET", path, ADMIN, None).await.1["correlations"][0].clone();
    assert_eq!(link["config"]["target"]["format"], "table", "{link}");

    // Variables read out of a field, the empty row left out.
    let more = "&read0=regex&read_field0=msg&read_pattern0=app%3D(%5Cw%2B)&read_name0=app&read1=&read_field1=";
    let more = form.replace("&action=save", &format!("{more}&action=save"));
    assert_eq!(
        send(&pool, "superadmin", "/sources/correlations", Some(&more)).await.0,
        303
    );
    let read = json!([{ "type": "regex", "field": "msg", "expression": "app=(\\w+)", "mapValue": "app" }]);
    let link = call(&pool, "GET", path, ADMIN, None).await.1["correlations"][0].clone();
    assert_eq!(link["config"]["transformations"], read, "{link}");
    let (_, _, html) = send(&pool, "superadmin", "/sources/correlations", None).await;
    assert!(
        html.contains("value=\"regex\" selected") && html.contains("name=\"read1\""),
        "{html}"
    );

    let form = format!("source=demo&uid={uid}&action=delete");
    assert_eq!(
        send(&pool, "superadmin", "/sources/correlations", Some(&form)).await.0,
        303
    );
    assert_eq!(call(&pool, "GET", path, ADMIN, None).await.1["correlations"], json!([]));
}

#[sqlx::test]
async fn folders_and_sources_can_be_starred(pool: PgPool) {
    let (admin, user) = (ADMIN, Some("user"));
    for title in ["Alpha", "Beta"] {
        let folder = json!({ "uid": title.to_lowercase(), "title": title });
        assert_eq!(call(&pool, "POST", "/api/folders", admin, Some(folder)).await.0, 200);
        let source = json!({ "uid": title.to_lowercase(), "name": title, "type": "testdata" });
        assert_eq!(
            call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
            200
        );
    }
    for path in ["/api/stars/folder/beta", "/api/stars/datasource/beta"] {
        assert_eq!(call(&pool, "PUT", path, user, None).await.0, 200, "{path}");
    }
    for path in [
        "/api/stars/folder/none",
        "/api/stars/datasource/none",
        "/api/stars/x/beta",
    ] {
        assert_eq!(call(&pool, "PUT", path, user, None).await.0, 404, "{path}");
    }
    let (_, found) = call(&pool, "GET", "/api/stars", user, None).await;
    assert_eq!(found, json!({ "folder": ["beta"], "datasource": ["beta"] }));
    assert_eq!(call(&pool, "GET", "/api/stars", admin, None).await.1, json!({}));

    for path in ["/dashboards", "/sources"] {
        let html = send(&pool, "user", path, None).await.2;
        let at = |text: &str| html.find(text).unwrap_or_else(|| panic!("no {text} in {html}"));
        assert!(at(">Beta<") < at(">Alpha<"), "starred ones come first: {html}");
    }
    assert!(
        send(&pool, "user", "/dashboards/f/beta", None)
            .await
            .2
            .contains(">Starred<")
    );
    assert_eq!(call(&pool, "DELETE", "/api/stars/folder/beta", user, None).await.0, 200);
    assert!(
        !send(&pool, "user", "/dashboards/f/beta", None)
            .await
            .2
            .contains(">Starred<")
    );
}

#[test]
fn cloud_settings_are_saved_in_the_shape_their_clients_read() {
    let old = json!({ "type": "stackdriver" });
    let form = HashMap::from([
        ("name".to_owned(), "G".to_owned()),
        ("x_authenticationType".to_owned(), "jwt".to_owned()),
        ("x_defaultProject".to_owned(), "p1".to_owned()),
        (
            "x_privateKey".to_owned(),
            "-----BEGIN-----\nabc\n-----END-----".to_owned(),
        ),
    ]);
    let body = settings(&old, &form);
    assert_eq!(
        body["jsonData"],
        json!({ "authenticationType": "jwt", "defaultProject": "p1" })
    );
    assert_eq!(
        body["secureJsonData"]["privateKey"],
        "-----BEGIN-----\nabc\n-----END-----"
    );

    // A tick box is true or false, and one that was not offered keeps what is stored.
    let old = json!({ "type": "grafana-opensearch-datasource", "jsonData": { "sigV4Auth": true } });
    assert_eq!(settings(&old, &HashMap::new())["jsonData"]["sigV4Auth"], true);
    let off = HashMap::from([("has_x_sigV4Auth".to_owned(), "1".to_owned())]);
    assert_eq!(settings(&old, &off)["jsonData"]["sigV4Auth"], false);

    let old = json!({ "type": "tempo", "jsonData": { "streamingEnabled": { "metrics": true } } });
    let on = HashMap::from(["has_x_", "x_"].map(|p| (format!("{p}streamingEnabled.search"), "on".to_owned())));
    let body = settings(&old, &on);
    assert_eq!(
        body["jsonData"]["streamingEnabled"],
        json!({ "metrics": true, "search": true })
    );
    let tempo = extras("tempo");
    let search = tempo.iter().find(|x| x.0 == "streamingEnabled.search").unwrap();
    assert!(extra_of(&body, search).on);

    // A cloud set through the API stays in the list of choices.
    let source = json!({ "type": "cloudwatch", "jsonData": { "authType": "arn" } });
    let extra = extra_of(&source, &extras("cloudwatch")[0]);
    assert!(extra.options.iter().any(|o| o.0 == "arn") && extra.value == "arn");
}

#[sqlx::test]
async fn tls_boxes_are_stored_on_the_source(pool: PgPool) {
    let body = json!({ "name": "P", "uid": "p", "type": "prometheus", "url": "http://p.test:9090" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let form = "name=P&url=http%3A%2F%2Fp.test%3A9090&tls_skip=on&version=1&action=save";
    let (status, _, html) = send(&pool, "superadmin", "/sources/edit/p", Some(form)).await;
    assert_eq!(status, 303, "{html}");
    let (_, source) = call(&pool, "GET", "/api/datasources/uid/p", ADMIN, None).await;
    assert_eq!(source["jsonData"]["tlsSkipVerify"], true, "{source}");
}

#[sqlx::test]
async fn an_influx_source_needs_the_fields_of_its_language(pool: PgPool) {
    let try_it = async |fields: &str| {
        let form = format!("name=I&url=http%3A%2F%2Finflux%3A8086&{fields}");
        send(&pool, "superadmin", "/sources/new/influxdb", Some(&form)).await
    };
    let (status, _, html) = try_it("x_version=Flux&x_organization=o").await;
    assert!(status == 400 && html.contains("Flux needs"), "{html}");
    assert_eq!(try_it("x_version=InfluxQL").await.0, 400);
    assert_eq!(try_it("x_version=InfluxQL&x_dbName=d").await.0, 303);
}

#[test]
fn every_kind_with_query_boxes_has_a_source_form() {
    for (kind, ..) in TYPES {
        let queryable = !crate::ui::query_fields::fields(kind).is_empty();
        assert_eq!(queryable, kind != "alertmanager", "{kind}");
    }
}

#[test]
fn settings_inside_objects_and_lists_come_back_unchanged() {
    for (kind, stored) in [
        (
            "prometheus",
            json!({ "exemplarTraceIdDestinations": [{ "name": "traceID", "datasourceUid": "tempo", "urlDisplayLabel": "Trace" }] }),
        ),
        (
            "tempo",
            json!({ "serviceMap": { "datasourceUid": "prom" }, "tracesToLogsV2": { "datasourceUid": "loki", "spanStartTimeShift": "1m" } }),
        ),
        ("loki", json!({ "splitDuration": "1d" })),
    ] {
        let old = json!({ "type": kind, "jsonData": stored });
        let form: HashMap<String, String> = boxes(kind)
            .map(|setup| (format!("x_{}", setup.0), extra_of(&old, setup).value))
            .collect();
        assert_eq!(settings(&old, &form)["jsonData"], stored, "{kind}");
    }
    let old = json!({ "type": "tempo", "jsonData": {} });
    let form = HashMap::from([("x_serviceMap.datasourceUid".to_owned(), "prom".to_owned())]);
    assert_eq!(settings(&old, &form)["jsonData"]["serviceMap"]["datasourceUid"], "prom");
    let cleared = HashMap::from([("x_exemplarTraceIdDestinations.0.name".to_owned(), String::new())]);
    let old = json!({ "type": "prometheus", "jsonData": { "exemplarTraceIdDestinations": [{ "name": "traceID" }] } });
    assert!(
        settings(&old, &cleared)["jsonData"]
            .get("exemplarTraceIdDestinations")
            .is_none()
    );
}

#[test]
fn tags_and_tables_of_settings_are_shown_and_stored() {
    let old = json!({ "type": "tempo", "jsonData": {
        "tracesToMetrics": { "datasourceUid": "prom", "tags": [{ "key": "service.name", "value": "service" }, { "key": "pod" }],
            "queries": [{ "name": "Rate", "query": "up", "other": 1 }, { "query": "gone" }] } } });
    let shown = |key: &str| {
        let setup = boxes("tempo").find(|setup| setup.0 == key).unwrap();
        extra_of(&old, setup)
    };
    assert_eq!(shown("tracesToMetrics.tags").value, "service.name=service, pod");
    let rows = shown("tracesToMetrics.queries").rows;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        (rows[0][1].key.as_str(), rows[0][1].value.as_str()),
        ("tracesToMetrics.queries.0.name", "Rate")
    );
    let form = HashMap::from(
        [
            ("x_tracesToMetrics.tags", "pod=p"),
            ("x_tracesToMetrics.queries.0.query", "down"),
            ("x_tracesToMetrics.queries.0.name", "Rate"),
            ("x_tracesToMetrics.queries.1.query", ""),
            ("x_tracesToMetrics.queries.2.query", "new"),
            ("x_spanBar.type", "Tag"),
            ("x_spanBar.tag", "http.path"),
            ("has_x_traceQuery.timeShiftEnabled", "1"),
            ("x_traceQuery.timeShiftEnabled", "on"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned())),
    );
    let saved = settings(&old, &form)["jsonData"].clone();
    assert_eq!(
        saved,
        json!({
            "tracesToMetrics": { "datasourceUid": "prom", "tags": [{ "key": "pod", "value": "p" }],
                "queries": [{ "name": "Rate", "query": "down", "other": 1 }, { "query": "new" }] },
            "spanBar": { "type": "Tag", "tag": "http.path" },
            "traceQuery": { "timeShiftEnabled": true },
        })
    );
}

#[test]
fn what_a_box_cannot_show_stays_as_stored() {
    let old = json!({ "type": "influxdb", "uid": "i", "url": "http://i", "jsonData": { "dbName": 7 } });
    let form: HashMap<String, String> = [("url", "http://i"), ("x_dbName", ""), ("x_version", "InfluxQL")]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into();
    let body = settings(&old, &form);
    assert_eq!(body["jsonData"], json!({ "dbName": 7 }));
    // Sign-in was off before and stays off, so a password used elsewhere is not removed.
    assert!(body["secureJsonData"].get("basicAuthPassword").is_none());

    let old = json!({ "type": "postgres", "uid": "p", "jsonData": {} });
    let form = HashMap::from([("sslmode".to_owned(), "prefer".to_owned())]);
    assert_eq!(settings(&old, &form)["jsonData"], json!({}));
}

#[sqlx::test]
async fn an_admin_sets_label_rules_with_a_plain_form(pool: PgPool) {
    let body = json!({ "name": "L", "uid": "l", "type": "loki", "url": "http://10.0.0.1:3100",
        "basicAuth": true, "basicAuthUser": "7" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let team = call(&pool, "POST", "/api/teams", ADMIN, Some(json!({ "name": "Dev" })))
        .await
        .1;
    let team = team["uid"].as_str().unwrap().to_owned();
    let edit = "/sources/edit/l";

    let (_, _, html) = send(&pool, "superadmin", edit, None).await;
    assert!(
        html.contains("Label rules") && html.contains(&format!("name=\"rules_{team}\"")),
        "{html}"
    );
    let (_, _, html) = send(&pool, "user", edit, None).await;
    assert!(!html.contains("Label rules"), "{html}");
    let form = format!("action=label-rules&rules_{team}=%7Bapp%3D%22a%22%7D");
    assert_eq!(send(&pool, "user", edit, Some(&form)).await.0, 403);

    let wrong = format!("action=label-rules&rules_{team}=app%3Da");
    let (status, _, html) = send(&pool, "superadmin", edit, Some(&wrong)).await;
    assert!(
        status == 400 && html.contains("is not a selector") && html.contains("app=a</textarea>"),
        "{html}"
    );

    let (status, location, _) = send(&pool, "superadmin", edit, Some(&form)).await;
    assert_eq!((status, location), (303, format!("{edit}?saved=1")));
    let listed = call(&pool, "GET", "/api/datasources/uid/l/lbac/teams", ADMIN, None)
        .await
        .1;
    assert_eq!(listed["rules"][0]["rules"], json!(["{app=\"a\"}"]));
}
