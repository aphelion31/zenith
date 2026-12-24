//! Alert pages through the full router, with the built-in test data source.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{tests::call, ui::dashboards::tests::send};

const ADMIN: Option<&str> = Some("superadmin");
const RULES: &str = "/api/v1/provisioning/alert-rules";

async fn api(pool: &PgPool, method: &str, path: &str, body: Value) -> Value {
    let (status, out) = call(pool, method, path, ADMIN, Some(body)).await;
    assert!((200..300).contains(&status), "{path}: {status} {out}");
    out
}

async fn setup(pool: &PgPool) {
    api(
        pool,
        "POST",
        "/api/datasources",
        json!({ "name": "Test data", "uid": "test", "type": "testdata", "isDefault": true }),
    )
    .await;
    api(
        pool,
        "POST",
        "/api/folders",
        json!({ "uid": "infra", "title": "Infra" }),
    )
    .await;
}

async fn add(pool: &PgPool, uid: &str, title: &str) {
    let rule = json!({
        "uid": uid, "folderUID": "infra", "ruleGroup": "disk", "title": title, "condition": "A",
        "data": [{ "refId": "A", "datasourceUid": "test", "relativeTimeRange": { "from": 600, "to": 0 },
            "model": { "scenarioId": "csv_metric_values", "stringInput": "1", "extra": true } }],
        "noDataState": "NoData", "execErrState": "Error", "for": "5m",
        "labels": { "team": "ops" }, "annotations": { "__panelId__": "3", "owner": "sre" }
    });
    api(pool, "POST", RULES, rule).await;
}

async fn stored(pool: &PgPool, uid: &str) -> (u16, Value) {
    call(pool, "GET", &format!("{RULES}/{uid}"), ADMIN, None).await
}

/// The new rule form as a browser posts it without script.
fn form(title: &str, threshold: &str, action: &str) -> String {
    format!(
        "title={title}&folder=infra&group=disk&every=30&condition=B&pending=1m&keep_firing=&no_data=NoData&failed=Error\
         &labels=team%3Ddb&summary=Full&description=&runbook_url=&annotations=&receiver=\
         &name0=A&source0=test&window0=10m&text0=5%2C9&kind0=threshold&reducer0=last&test0=gt&value0=0&value20=\
         &name1=B&source1=__expr__&window1=&text1=A&kind1=threshold&reducer1=last&test1=gt&value1={threshold}&value21=\
         &name2=C&source2=&window2=&text2=&kind2=threshold&reducer2=last&test2=gt&value2=0&value22=\
         &action={action}"
    )
}

#[sqlx::test]
async fn an_empty_list_says_what_to_do_and_viewers_cannot_add(pool: PgPool) {
    setup(&pool).await;
    let (status, _, html) = send(&pool, "superadmin", "/alerting", None).await;
    assert!(status == 200 && html.contains("Add a rule to start watching") && html.contains("/alerting/new"));
    assert!(html.contains("Nothing fires right now"));
    let (status, _, html) = send(&pool, "user", "/alerting", None).await;
    assert!(status == 200 && !html.contains("/alerting/new") && html.contains("An editor of a folder"));
    assert_eq!(send(&pool, "user", "/alerting/new", None).await.0, 403);
    assert_eq!(
        send(&pool, "user", "/alerting/new", Some(&form("x", "1", "save")))
            .await
            .0,
        403
    );
}

#[sqlx::test]
async fn the_list_filters_escapes_and_hides_changes_from_viewers(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "full", "Disk <full>").await;
    add(&pool, "lag", "Replica lag").await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting", None).await;
    assert!(html.contains("Infra / disk") && html.contains("Not checked yet"));
    assert!(html.contains("Disk &#60;full&#62;") && !html.contains("<full>"));
    assert!(html.contains("/alerting/rules/full/pause?"));
    assert!(!html.contains("style=") && !html.contains(" onclick="));

    let (_, _, html) = send(&pool, "superadmin", "/alerting?q=replica", None).await;
    assert!(html.contains("Replica lag") && !html.contains("Disk &#60;"));
    let (_, _, html) = send(&pool, "superadmin", "/alerting?state=firing", None).await;
    assert!(html.contains("No rule matches") && !html.contains("Replica lag"));
    let (_, _, html) = send(&pool, "superadmin", "/alerting?folder=other", None).await;
    assert!(html.contains("No rule matches"));

    let (_, _, html) = send(&pool, "user", "/alerting", None).await;
    assert!(html.contains("Replica lag") && !html.contains("/pause") && !html.contains("/delete"));
}

#[sqlx::test]
async fn rules_are_paused_and_deleted_with_plain_forms(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "full", "Disk full").await;
    let pause = "/alerting/rules/full/pause?q=disk";
    assert_eq!(send(&pool, "user", pause, Some("paused=true")).await.0, 403);
    assert_eq!(stored(&pool, "full").await.1["isPaused"], false);
    let (status, location, _) = send(&pool, "superadmin", pause, Some("paused=true")).await;
    assert_eq!((status, location.as_str()), (303, "/alerting?q=disk"));
    assert_eq!(stored(&pool, "full").await.1["isPaused"], true);
    let (_, _, html) = send(&pool, "superadmin", "/alerting?state=paused", None).await;
    assert!(html.contains("Disk full") && html.contains("Resume"));

    let delete = "/alerting/rules/full/delete";
    assert_eq!(send(&pool, "user", delete, Some("")).await.0, 403);
    assert_eq!(stored(&pool, "full").await.0, 200);
    assert_eq!(send(&pool, "superadmin", delete, Some("")).await.0, 303);
    assert_eq!(stored(&pool, "full").await.0, 404);
}

#[sqlx::test]
async fn the_editor_previews_creates_and_reports_mistakes(pool: PgPool) {
    setup(&pool).await;
    let (status, _, html) = send(&pool, "superadmin", "/alerting/new", None).await;
    assert!(status == 200 && html.contains("name=\"source2\"") && html.contains("Test data (testdata)"));

    let (status, _, html) = send(
        &pool,
        "superadmin",
        "/alerting/new",
        Some(&form("Load", "7", "preview")),
    )
    .await;
    assert!(status == 200 && html.contains("Would alert"), "{html}");
    let empty = call(&pool, "GET", RULES, ADMIN, None).await.1;
    assert_eq!(empty, json!([]), "a preview saves nothing");

    let (status, _, html) = send(&pool, "superadmin", "/alerting/new", Some(&form("Load", "x", "save"))).await;
    assert!(status == 400 && html.contains("the threshold needs a number") && html.contains("value=\"Load\""));

    let (status, location, html) = send(&pool, "superadmin", "/alerting/new", Some(&form("Load", "7", "save"))).await;
    assert_eq!(status, 303, "{html}");
    let uid = location.strip_prefix("/alerting/rules/").unwrap();
    let rule = stored(&pool, uid).await.1;
    assert_eq!(rule["data"].as_array().unwrap().len(), 2, "the unused box is left out");
    assert_eq!(
        rule["data"][1]["model"]["conditions"][0]["evaluator"]["params"],
        json!([7.0])
    );
    assert_eq!(
        (&rule["labels"]["team"], &rule["annotations"]["summary"]),
        (&json!("db"), &json!("Full"))
    );
    let group = "/api/v1/provisioning/folder/infra/rule-groups/disk";
    assert_eq!(call(&pool, "GET", group, ADMIN, None).await.1["interval"], 30);

    let (status, _, html) = send(&pool, "user", &location, None).await;
    assert!(status == 200 && html.contains("Threshold") && html.contains("30s") && !html.contains("/edit"));
}

#[sqlx::test]
async fn editing_keeps_what_the_form_does_not_show(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "full", "Disk full").await;
    let edit = "/alerting/rules/full/edit";
    let (status, _, html) = send(&pool, "superadmin", edit, None).await;
    assert!(status == 200 && html.contains("owner=sre") && !html.contains("__panelId__"));
    assert_eq!(send(&pool, "user", edit, None).await.0, 403);
    assert_eq!(
        send(&pool, "superadmin", "/alerting/rules/none/edit", None).await.0,
        404
    );

    let posted = "title=Disk&folder=infra&group=disk&every=&condition=A&pending=5m&no_data=OK&failed=Error\
                  &annotations=owner%3Dsre&name0=A&source0=test&window0=5m&text0=2";
    let (status, _, html) = send(&pool, "superadmin", edit, Some(posted)).await;
    assert_eq!(status, 303, "{html}");
    let rule = stored(&pool, "full").await.1;
    assert_eq!((&rule["title"], &rule["noDataState"]), (&json!("Disk"), &json!("OK")));
    assert_eq!(rule["data"][0]["model"]["extra"], true);
    assert_eq!(rule["data"][0]["relativeTimeRange"]["from"], 300);
    assert_eq!(rule["annotations"]["__panelId__"], "3");
}
