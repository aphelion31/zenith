//! Alert pages through the full router, with the built-in test data source.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{tests::call, ui::dashboards::tests::send};

const ADMIN: Option<&str> = Some("superadmin");
const RULES: &str = "/api/v1/provisioning/alert-rules";

async fn api(pool: &PgPool, method: &str, path: &str, body: Value) -> Value {
    let (status, out) = call(pool, method, path, ADMIN, Some(body)).await;
    assert!((200..300).contains(&status), "{path}: {status} {out}");
    // These tests change on the pages what they set up over the API, which would lock it.
    sqlx::query("DELETE FROM alert_provenance").execute(pool).await.unwrap();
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

#[sqlx::test]
async fn a_recording_rule_is_made_marked_and_kept_on_edit(pool: PgPool) {
    setup(&pool).await;
    let posted = form("Rate", "1", "save") + "&metric=disk%3Arate&target=";
    let (status, location, html) = send(&pool, "superadmin", "/alerting/new", Some(&posted)).await;
    assert_eq!(status, 303, "{html}");
    let uid = location.strip_prefix("/alerting/rules/").unwrap();
    assert_eq!(stored(&pool, uid).await.1["record"]["metric"], "disk:rate");
    let (_, _, html) = send(&pool, "user", "/alerting", None).await;
    assert!(html.contains("Records a metric"));
    let (_, _, html) = send(&pool, "superadmin", &format!("{location}/edit"), None).await;
    assert!(html.contains("value=\"disk:rate\""));
}

#[sqlx::test]
async fn firing_alerts_are_listed_with_their_contact_point_and_can_be_silenced(pool: PgPool) {
    setup(&pool).await;
    let (status, _, html) = send(&pool, "user", "/alerting/firing", None).await;
    assert!(status == 200 && html.contains("Nothing fires right now"));
    add(&pool, "full", "Disk <full>").await;
    sqlx::query(
        "INSERT INTO alert_instance (org_id, rule_uid, key, labels, state, value, reason, missed, queries)
         SELECT org_id, uid, 'a', '{\"host\": \"a\"}', '{\"state\": \"Firing\", \"since\": 1798092000}', 1, '', 0, '{}'
         FROM alert_rule WHERE uid = 'full'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_, _, html) = send(&pool, "superadmin", "/alerting/firing", None).await;
    assert!(html.contains("sent to empty") && html.contains("/alerting/silences/new?matchers="));
    assert!(html.contains("host=a") && !html.contains("<full>"));
    let (_, _, html) = send(&pool, "user", "/alerting/firing", None).await;
    assert!(!html.contains("/alerting/silences/new"));
    let (_, _, html) = send(&pool, "superadmin", "/alerting/silences/new?matchers=host%3Da", None).await;
    assert!(html.contains(">host=a</textarea>") && html.contains("Disk &#60;full&#62;"));
    let (_, _, html) = send(&pool, "user", "/", None).await;
    assert!(html.contains("Broken now") && html.contains("host=a"), "{html}");
    sqlx::query("DELETE FROM alert_instance").execute(&pool).await.unwrap();
    let (_, _, html) = send(&pool, "user", "/", None).await;
    assert!(html.contains("Nothing fires right now"), "{html}");
    let (status, _, html) = send(&pool, "user", "/alerting/firing?filter=broken", None).await;
    assert!(status == 400 && html.contains("A filter looks like"));
    let (_, _, html) = send(&pool, "user", "/alerting/firing?filter=host%3Db", None).await;
    assert!(html.contains("No firing alert matches"));
}

#[sqlx::test]
async fn silences_are_created_changed_and_ended_with_plain_forms(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/alerting/silences", None).await;
    assert!(html.contains("No silence yet") && !html.contains("/alerting/silences/new"));
    let form = "matchers=team%3D%22db%22%0Ahost%21~%22a.*%22&starts=&ends=&duration=2h&comment=%3Cwork%3E&action=save";
    assert_eq!(send(&pool, "user", "/alerting/silences/new", Some(form)).await.0, 403);
    for (bad, said) in [
        ("matchers=team&duration=2h&comment=x", "a matcher looks like"),
        ("matchers=team%3Ddb&duration=&comment=x", "Give an end time"),
        (
            "matchers=team%3Ddb&starts=soon&duration=1h&comment=x",
            "a time looks like",
        ),
        ("matchers=team%3Ddb&duration=1h&comment=", "Say why"),
    ] {
        let (status, _, html) = send(&pool, "superadmin", "/alerting/silences/new", Some(bad)).await;
        assert!(status == 400 && html.contains(said), "{said}");
    }
    let (status, location, html) = send(&pool, "superadmin", "/alerting/silences/new", Some(form)).await;
    assert_eq!((status, location.as_str()), (303, "/alerting/silences"), "{html}");

    let api = "/api/alertmanager/grafana/api/v2/silences";
    let saved = call(&pool, "GET", api, ADMIN, None).await.1[0].clone();
    assert_eq!(saved["matchers"][1]["isRegex"], true);
    assert_eq!(saved["matchers"][1]["isEqual"], false);
    let path = format!("/alerting/silences/{}", saved["id"].as_str().unwrap());
    let (_, _, html) = send(&pool, "superadmin", "/alerting/silences", None).await;
    assert!(html.contains("Active") && html.contains("&#60;work&#62;") && html.contains("/end"));

    let (status, _, html) = send(&pool, "user", &path, None).await;
    assert!(status == 200 && !html.contains("Save silence"));
    let changed = "matchers=team%3Dweb&starts=&ends=2999-01-01T00%3A00&duration=&comment=later";
    assert_eq!(send(&pool, "superadmin", &path, Some(changed)).await.0, 303);
    assert_eq!(call(&pool, "GET", api, ADMIN, None).await.1[0]["comment"], "later");

    assert_eq!(send(&pool, "user", &format!("{path}/end"), Some("")).await.0, 403);
    assert_eq!(send(&pool, "superadmin", &format!("{path}/end"), Some("")).await.0, 303);
    let ended = call(&pool, "GET", api, ADMIN, None).await.1[0].clone();
    assert_eq!(ended["status"]["state"], "expired");
    let (_, _, html) = send(&pool, "superadmin", "/alerting/silences", None).await;
    assert!(html.contains("Ended") && !html.contains("/end\""));
}

#[sqlx::test]
async fn contact_points_have_typed_fields_and_never_show_credentials(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/alerting/contacts", None).await;
    assert!(html.contains("No contact point yet") && !html.contains("/alerting/contacts/new"));
    assert_eq!(send(&pool, "user", "/alerting/contacts/new", None).await.0, 403);
    let (_, _, html) = send(&pool, "superadmin", "/alerting/contacts/new?kind=telegram", None).await;
    assert!(html.contains("name=\"s_bottoken\"") && html.contains("type=\"password\""));

    let form = "kind=telegram&name=%3Cops%3E&s_bottoken=123%3Asecret&s_chatid=42";
    assert_eq!(send(&pool, "user", "/alerting/contacts/new", Some(form)).await.0, 403);
    let (status, _, html) = send(
        &pool,
        "superadmin",
        "/alerting/contacts/new",
        Some("kind=telegram&name=x"),
    )
    .await;
    assert!(status == 400 && html.contains("Telegram needs a bottoken"));
    let (status, _, html) = send(&pool, "superadmin", "/alerting/contacts/new", Some(form)).await;
    assert_eq!(status, 303, "{html}");

    let api = "/api/v1/provisioning/contact-points";
    let uid = call(&pool, "GET", api, ADMIN, None).await.1[0]["uid"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!("/alerting/contacts/{uid}");
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(html.contains("[REDACTED]") && !html.contains("123:secret"));
    let (_, _, html) = send(&pool, "user", "/alerting/contacts", None).await;
    assert!(html.contains("&#60;ops&#62;") && !html.contains("Send test"));

    let changed = "kind=telegram&name=%3Cops%3E&s_bottoken=%5BREDACTED%5D&s_chatid=7&quiet=true";
    let (status, _, html) = send(&pool, "superadmin", &path, Some(changed)).await;
    assert_eq!(status, 303, "{html}");
    let saved = call(&pool, "GET", api, ADMIN, None).await.1[0].clone();
    assert_eq!(saved["settings"]["chatid"], "7");
    assert_eq!(saved["settings"]["bottoken"], "[REDACTED]");

    assert_eq!(send(&pool, "user", &format!("{path}/test"), Some("")).await.0, 403);
    assert_eq!(send(&pool, "user", &format!("{path}/delete"), Some("")).await.0, 403);
    assert_eq!(
        send(&pool, "superadmin", &format!("{path}/delete"), Some("")).await.0,
        303
    );
    assert_eq!(call(&pool, "GET", api, ADMIN, None).await.1, json!([]));
}

#[sqlx::test]
async fn a_failed_test_message_says_why(pool: PgPool) {
    let api_path = "/api/v1/provisioning/contact-points";
    // Port 1 refuses the connection.
    let point =
        json!({ "uid": "hook", "name": "ops", "type": "webhook", "settings": { "url": "http://127.0.0.1:1/x" } });
    api(&pool, "POST", api_path, point).await;
    let (status, _, html) = send(&pool, "superadmin", "/alerting/contacts/hook/test", Some("")).await;
    assert!(
        status == 200 && html.contains("class=\"failure\"") && html.contains("webhook hook:"),
        "{html}"
    );
}

#[sqlx::test]
async fn templates_are_written_listed_and_removed(pool: PgPool) {
    let (_, _, html) = send(&pool, "superadmin", "/alerting/templates", None).await;
    assert!(html.contains("No template yet"));
    assert_eq!(send(&pool, "user", "/alerting/templates/edit", None).await.0, 403);
    let new = "stored=&version=&name=short&body=%7B%7B+define+%22short%22+%7D%7D%3Cb%3E%7B%7B+end+%7D%7D";
    assert_eq!(send(&pool, "user", "/alerting/templates/edit", Some(new)).await.0, 403);
    assert_eq!(
        send(&pool, "superadmin", "/alerting/templates/edit", Some(new)).await.0,
        303
    );
    let (status, _, html) = send(&pool, "superadmin", "/alerting/templates/edit", Some(new)).await;
    assert!(status == 409 && html.contains("exists already"));
    let broken = "stored=short&version=&body=%7B%7B+if+%7D%7D";
    let (status, _, html) = send(&pool, "superadmin", "/alerting/templates/edit", Some(broken)).await;
    assert!(status == 400 && html.contains("cannot be parsed"));
    let (_, _, html) = send(&pool, "user", "/alerting/templates/edit?name=short", None).await;
    assert!(html.contains("&#60;b&#62;") && !html.contains("Save template"));
    assert_eq!(
        send(&pool, "user", "/alerting/templates/delete?name=short", Some(""))
            .await
            .0,
        403
    );
    assert_eq!(
        send(&pool, "superadmin", "/alerting/templates/delete?name=short", Some(""))
            .await
            .0,
        303
    );
    let (_, _, html) = send(&pool, "superadmin", "/alerting/templates", None).await;
    assert!(html.contains("No template yet"));
}

#[sqlx::test]
async fn groups_change_their_interval_and_can_be_deleted(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/alerting/groups", None).await;
    assert!(html.contains("No group yet"));
    setup(&pool).await;
    add(&pool, "full", "Disk <full>").await;
    let (_, _, html) = send(&pool, "user", "/alerting/groups", None).await;
    assert!(html.contains("Infra / disk") && !html.contains("Save interval") && !html.contains("<full>"));
    let save = "folder=infra&group=disk&every=120";
    assert_eq!(send(&pool, "user", "/alerting/groups", Some(save)).await.0, 403);
    let (status, _, html) = send(
        &pool,
        "superadmin",
        "/alerting/groups",
        Some("folder=infra&group=disk&every=7"),
    )
    .await;
    assert!(status == 400 && html.contains("multiple of 10"));
    assert_eq!(send(&pool, "superadmin", "/alerting/groups", Some(save)).await.0, 303);
    let group = "/api/v1/provisioning/folder/infra/rule-groups/disk";
    assert_eq!(call(&pool, "GET", group, ADMIN, None).await.1["interval"], 120);
    let delete = "folder=infra&group=disk&action=delete";
    assert_eq!(send(&pool, "superadmin", "/alerting/groups", Some(delete)).await.0, 303);
    assert_eq!(stored(&pool, "full").await.0, 404);
}

#[sqlx::test]
async fn mute_timings_are_written_from_typed_lists(pool: PgPool) {
    let path = "/alerting/mute-timings/edit";
    assert_eq!(send(&pool, "user", path, None).await.0, 403);
    let bad = "stored=&name=nights&times0=17%3A00&weekdays0=";
    let (status, _, html) = send(&pool, "superadmin", path, Some(bad)).await;
    assert!(status == 400 && html.contains("a time range looks like"));
    let new = "stored=&name=%3Cnights%3E&times0=00%3A00-09%3A00&weekdays0=saturday%2C+sunday&times1=&weekdays1=";
    assert_eq!(send(&pool, "user", path, Some(new)).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", path, Some(new)).await;
    assert_eq!(status, 303, "{html}");
    let api = "/api/v1/provisioning/mute-timings";
    let saved = call(&pool, "GET", api, ADMIN, None).await.1[0].clone();
    assert_eq!(saved["time_intervals"].as_array().unwrap().len(), 1);
    assert_eq!(saved["time_intervals"][0]["weekdays"], json!(["saturday", "sunday"]));
    let (_, _, html) = send(&pool, "user", "/alerting/mute-timings", None).await;
    assert!(html.contains("&#60;nights&#62;") && html.contains("00:00-09:00") && !html.contains("/delete"));
    let delete = "/alerting/mute-timings/delete?name=%3Cnights%3E";
    assert_eq!(send(&pool, "superadmin", delete, Some("")).await.0, 303);
    assert_eq!(call(&pool, "GET", api, ADMIN, None).await.1, json!([]));
}

#[sqlx::test]
async fn policies_show_what_they_inherit_and_can_be_edited(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/alerting/policies", None).await;
    assert!(html.contains("Every alert") && html.contains("empty") && !html.contains("Add policy inside"));
    assert_eq!(send(&pool, "user", "/alerting/policies/edit?at=", None).await.0, 403);
    api(
        &pool,
        "POST",
        "/api/v1/provisioning/contact-points",
        json!({ "name": "ops", "type": "webhook", "settings": { "url": "http://hook.test" } }),
    )
    .await;
    let version = |html: &str| {
        let rest = html.split("name=\"version\" value=\"").nth(1).unwrap();
        rest.split('"').next().unwrap().to_owned()
    };
    let (_, _, html) = send(&pool, "superadmin", "/alerting/policies/edit?parent=", None).await;
    let loaded = version(&html);
    let add = |team: &str, loaded: &str| {
        format!("version={loaded}&at=&new=1&matchers=team%3D{team}&receiver=ops&group_by=&wait=&interval=&repeat=1h")
    };
    let edit = "/alerting/policies/edit";
    assert_eq!(send(&pool, "user", edit, Some(&add("db", &loaded))).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", edit, Some(&add("db", &loaded))).await;
    assert_eq!(status, 303, "{html}");
    let (status, _, html) = send(&pool, "superadmin", edit, Some(&add("web", &loaded))).await;
    assert!(
        status == 409 && html.contains("changed meanwhile"),
        "an old form must not overwrite"
    );

    let (_, _, html) = send(&pool, "superadmin", "/alerting/policies", None).await;
    assert!(html.contains("team=&#34;db&#34;") && html.contains("inherited") && html.contains("1h"));
    let delete = format!("version={}&at=0&action=delete", version(&html));
    let change = "/alerting/policies/change";
    assert_eq!(send(&pool, "user", change, Some(&delete)).await.0, 403);
    assert_eq!(send(&pool, "superadmin", change, Some(&delete)).await.0, 303);
    let tree = call(&pool, "GET", "/api/v1/provisioning/policies", ADMIN, None).await.1;
    assert!(tree["routes"].is_null(), "{tree}");
}

#[sqlx::test]
async fn the_history_is_filtered_and_drawn_per_alert(pool: PgPool) {
    let (_, _, html) = send(&pool, "user", "/alerting/history", None).await;
    assert!(html.contains("No change of state"));
    setup(&pool).await;
    add(&pool, "full", "Disk <full>").await;
    sqlx::query(
        "INSERT INTO alert_history (org_id, rule_uid, at, labels, previous, current, value, reason)
         SELECT org_id, uid, to_timestamp(1798092000), '{\"host\": \"a\"}', 'Normal', 'Firing', 1, '' FROM alert_rule",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_, _, html) = send(&pool, "user", "/alerting/history", None).await;
    assert!(html.contains("host=a") && html.contains("Disk &#60;full&#62;") && !html.contains("<svg class"));
    let (_, _, html) = send(&pool, "user", "/alerting/history?rule=full", None).await;
    assert!(html.contains("<svg class=\"timeline\"") && html.contains("class=\"span Alerting\""));
    let (_, _, html) = send(&pool, "user", "/alerting/history?label=host%3Db", None).await;
    assert!(html.contains("No change of state matches"));
    let (status, _, _) = send(&pool, "user", "/alerting/history?from=yesterday", None).await;
    assert_eq!(status, 400);
}

#[sqlx::test]
async fn the_export_page_links_every_file(pool: PgPool) {
    let (status, _, html) = send(&pool, "user", "/alerting/export", None).await;
    assert!(status == 200 && html.contains("/api/v1/provisioning/policies/export?format=hcl&download=true"));
}

#[sqlx::test]
async fn a_recovery_threshold_is_shown_and_unknown_condition_fields_stay(pool: PgPool) {
    setup(&pool).await;
    let posted = form("Load", "90", "save") + "&unload1=80";
    let (status, location, html) = send(&pool, "superadmin", "/alerting/new", Some(&posted)).await;
    assert_eq!(status, 303, "{html}");
    let uid = location.strip_prefix("/alerting/rules/").unwrap();
    let mut rule = stored(&pool, uid).await.1;
    let condition = &mut rule["data"][1]["model"]["conditions"][0];
    assert_eq!(condition["unloadEvaluator"], json!({ "type": "lt", "params": [80.0] }));
    condition["operator"] = json!({ "type": "and" });
    api(&pool, "PUT", &format!("{RULES}/{uid}"), rule).await;

    let edit = format!("{location}/edit");
    let (_, _, html) = send(&pool, "superadmin", &edit, None).await;
    assert!(html.contains("name=\"unload1\" value=\"80\""), "{html}");
    let (status, _, html) = send(&pool, "superadmin", &edit, Some(&posted)).await;
    assert_eq!(status, 303, "{html}");
    let condition = stored(&pool, uid).await.1["data"][1]["model"]["conditions"][0].clone();
    assert_eq!(condition["operator"]["type"], "and");
    assert_eq!(condition["unloadEvaluator"]["params"], json!([80.0]));

    let cleared = form("Load", "90", "save");
    assert_eq!(send(&pool, "superadmin", &edit, Some(&cleared)).await.0, 303);
    let condition = stored(&pool, uid).await.1["data"][1]["model"]["conditions"][0].clone();
    assert!(condition["unloadEvaluator"].is_null() && condition["operator"].is_object());
}

/// Makes `user` an Editor and closes the data source `closed` to everyone but admins.
async fn editor_with_a_closed_source(pool: &PgPool) {
    setup(pool).await;
    send(pool, "user", "/alerting", None).await;
    let found = call(pool, "GET", "/api/org/users?query=user@", ADMIN, None).await.1;
    let member = format!("/api/org/users/{}", found[0]["userId"]);
    api(pool, "PATCH", &member, json!({ "role": "Editor" })).await;
    let source = json!({ "name": "Payroll numbers", "uid": "closed", "type": "testdata" });
    api(pool, "POST", "/api/datasources", source).await;
    let only_admins = json!({ "permissions": [
        { "builtInRole": "Viewer", "permission": "" }, { "builtInRole": "Editor", "permission": "" }
    ] });
    api(pool, "POST", "/api/access-control/datasources/closed", only_admins).await;
}

#[sqlx::test]
async fn editors_are_offered_only_data_sources_they_may_query(pool: PgPool) {
    editor_with_a_closed_source(&pool).await;
    let (status, _, html) = send(&pool, "user", "/alerting/new", None).await;
    assert!(
        status == 200 && html.contains("Test data") && !html.contains("Payroll numbers"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "superadmin", "/alerting/new", None).await;
    assert!(html.contains("Payroll numbers"));
}

#[sqlx::test]
async fn a_refused_group_interval_leaves_no_new_rule_behind(pool: PgPool) {
    editor_with_a_closed_source(&pool).await;
    add(&pool, "full", "Disk full").await;
    let mut other = stored(&pool, "full").await.1;
    other["data"][0]["datasourceUid"] = json!("closed");
    api(&pool, "PUT", &format!("{RULES}/full"), other).await;

    // Changing the interval rewrites the whole group, which this editor may not do.
    let (status, _, html) = send(&pool, "user", "/alerting/new", Some(&form("Load", "7", "save"))).await;
    assert_eq!(status, 403, "{html}");
    let rules = call(&pool, "GET", RULES, ADMIN, None).await.1;
    assert_eq!(rules.as_array().map(Vec::len), Some(1), "{rules}");
}

#[sqlx::test]
async fn webhook_signing_tls_and_headers_are_set_without_showing_secrets(pool: PgPool) {
    let posted = "kind=webhook&name=ops&s_url=https%3A%2F%2Fhooks.example%2Fx&s_headers=X-Team%3A+ops\
                  &s_hmacConfig.secret=signing-key&s_hmacConfig.timestampHeader=X-Time\
                  &s_tlsConfig.caCertificate=CA&s_tlsConfig.clientCertificate=CERT&s_tlsConfig.clientKey=private-key";
    let (status, _, html) = send(&pool, "superadmin", "/alerting/contacts/new", Some(posted)).await;
    assert_eq!(status, 303, "{html}");
    let api_path = "/api/v1/provisioning/contact-points";
    let saved = call(&pool, "GET", api_path, ADMIN, None).await.1[0].clone();
    assert_eq!(saved["settings"]["headers"], json!({ "X-Team": "ops" }));
    assert_eq!(saved["settings"]["hmacConfig"]["timestampHeader"], "X-Time");
    assert_eq!(saved["settings"]["tlsConfig"]["clientCertificate"], "CERT");

    let path = format!("/alerting/contacts/{}", saved["uid"].as_str().unwrap());
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(
        html.contains("X-Team: ops") && html.contains("value=\"X-Time\""),
        "{html}"
    );
    assert!(!html.contains("signing-key") && !html.contains("private-key"));

    let kept = posted
        .replace("signing-key", "%5BREDACTED%5D")
        .replace("private-key", "%5BREDACTED%5D");
    let (status, _, html) = send(&pool, "superadmin", &path, Some(&kept)).await;
    assert_eq!(status, 303, "{html}");
    let again = call(&pool, "GET", api_path, ADMIN, None).await.1[0].clone();
    assert_eq!(again["settings"], saved["settings"]);
}

#[sqlx::test]
async fn webhook_payload_and_oauth2_are_set_without_showing_secrets(pool: PgPool) {
    let posted = "kind=webhook&name=ops&s_url=https%3A%2F%2Fhooks.example%2Fx\
                  &s_payload.template=%7B%7B+.Status+%7D%7D&s_payload.vars=team%3A+ops\
                  &s_oauth2.client_id=zenith&s_oauth2.client_secret=oauth-secret\
                  &s_oauth2.token_url=https%3A%2F%2Fid.example%2Ftoken&s_oauth2.scopes=a%2C+b\
                  &s_oauth2.tls_config.clientCertificate=CERT&s_oauth2.tls_config.clientKey=private-key";
    let (status, _, html) = send(&pool, "superadmin", "/alerting/contacts/new", Some(posted)).await;
    assert_eq!(status, 303, "{html}");
    let api_path = "/api/v1/provisioning/contact-points";
    let saved = call(&pool, "GET", api_path, ADMIN, None).await.1[0].clone();
    let settings = &saved["settings"];
    assert_eq!(settings["payload"]["vars"], json!({ "team": "ops" }));
    assert_eq!(settings["oauth2"]["scopes"], json!(["a", "b"]));
    assert_eq!(settings["oauth2"]["tls_config"]["clientCertificate"], "CERT");
    assert_eq!(settings["oauth2.client_secret"], "[REDACTED]");
    assert_eq!(settings["oauth2.tls_config.clientKey"], "[REDACTED]");

    let path = format!("/alerting/contacts/{}", saved["uid"].as_str().unwrap());
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(html.contains("value=\"a, b\"") && html.contains("team: ops"), "{html}");
    assert!(!html.contains("oauth-secret") && !html.contains("private-key"));

    // The same nested names through the API are sealed too.
    let nested = json!({ "name": "api", "type": "webhook", "settings": { "url": "https://hooks.example/y",
        "oauth2": { "client_id": "id", "client_secret": "oauth-secret", "token_url": "https://id.example/token",
            "tls_config": { "clientCertificate": "CERT", "clientKey": "private-key" } } } });
    let (status, made) = call(&pool, "POST", api_path, ADMIN, Some(nested)).await;
    assert_eq!(status, 202, "{made}");
    let plain: Vec<String> = sqlx::query_scalar("SELECT settings::text FROM contact_point")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(
        !plain.concat().contains("private-key") && !plain.concat().contains("oauth-secret"),
        "{plain:?}"
    );
}

#[sqlx::test]
async fn sent_notifications_are_listed_only_for_folders_one_may_see(pool: PgPool) {
    editor_with_a_closed_source(&pool).await;
    add(&pool, "full", "Disk full").await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/notifications", None).await;
    assert!(html.contains("Nothing was sent"), "{html}");

    let hook = json!({ "uid": "hook", "name": "ops", "type": "webhook", "settings": { "url": "http://h" } });
    api(&pool, "POST", "/api/v1/provisioning/contact-points", hook).await;
    sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error)
         SELECT org_id, now(), 'ops', 'hook', 'firing', $1, 'refused by 10.0.0.1' FROM contact_point",
    )
    .bind(json!([{ "status": "firing", "labels": { "alertname": "Disk <full>" }, "url": "/alerting/rules/full" }]))
    .execute(&pool)
    .await
    .unwrap();

    let historian = "/apis/historian.alerting.grafana.app/v0alpha1/namespaces/default/notifications/queryalerts";
    let id: i64 = sqlx::query_scalar("SELECT id FROM notification_history LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE notification_history SET group_labels = $1, group_key = $2, duration_ns = $3, retry = $4, integration_index = $5, integration_kind = $6 WHERE id = $7")
        .bind(json!({"team":"ops"})).bind("group").bind(10_i64).bind(false).bind(0_i64).bind("webhook").bind(id).execute(&pool).await.unwrap();
    let request = json!({"uuid":id.to_string()});
    assert_eq!(
        crate::tests::call(&pool, "POST", historian, None, Some(request.clone()))
            .await
            .0,
        401
    );
    let admin = crate::tests::call(&pool, "POST", historian, ADMIN, Some(request.clone())).await;
    assert_eq!(admin.0, 200);
    assert_eq!(admin.1["alerts"].as_array().unwrap().len(), 1);
    let listing = "/apis/historian.alerting.grafana.app/v0alpha1/namespaces/default/notification/query";
    let listed = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({}))).await;
    assert_eq!(listed.0, 200);
    assert_eq!(listed.1["entries"].as_array().unwrap().len(), 1);
    let entry = &listed.1["entries"][0];
    let timestamp = entry["timestamp"]
        .as_str()
        .unwrap()
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    let pipeline = entry["pipelineTime"]
        .as_str()
        .unwrap()
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    assert_eq!((timestamp - pipeline).num_nanoseconds(), Some(10));
    let filtered = json!({"groupLabels":[{"label":"team","type":"=","value":"ops"}]});
    assert_eq!(
        crate::tests::call(&pool, "POST", listing, ADMIN, Some(filtered.clone()))
            .await
            .0,
        200
    );
    assert_eq!(
        crate::tests::call(&pool, "POST", listing, Some("user"), Some(filtered))
            .await
            .0,
        200
    );
    let old_id: i64 = sqlx::query_scalar("INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error) SELECT org_id, at - interval '1 second', receiver, integration, status, alerts, error FROM notification_history WHERE id = $1 RETURNING id")
        .bind(id).fetch_one(&pool).await.unwrap();
    let both = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({}))).await;
    assert_eq!(both.0, 200);
    let entries = both.1["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    let old_id_text = old_id.to_string();
    let old = entries
        .iter()
        .find(|entry| entry["uuid"].as_str() == Some(old_id_text.as_str()))
        .unwrap();
    assert_eq!(old["groupLabels"], json!({}));
    assert_eq!(old["groupKey"], "");
    assert_eq!(old["duration"], 0);
    assert_eq!(old["retry"], false);
    assert_eq!(old["integrationIndex"], 0);
    let filtered = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"groupLabels":[{"label":"team","type":"=","value":"ops"}]})),
    )
    .await;
    assert_eq!(filtered.0, 200);
    assert_eq!(filtered.1["entries"].as_array().unwrap().len(), 1);
    sqlx::query("DELETE FROM notification_history WHERE id = $1")
        .bind(old_id)
        .execute(&pool)
        .await
        .unwrap();
    let matched = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"outcome":"error", "status":"firing", "receiver":"ops", "ruleUID":"full"})),
    )
    .await;
    assert_eq!(matched.1["entries"].as_array().unwrap().len(), 1);
    let missed = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({"outcome":"success"}))).await;
    assert_eq!(missed.1["entries"], json!([]));
    let labels = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"labels":[{"label":"alertname","type":"=","value":"Disk <full>"}]})),
    )
    .await;
    assert_eq!(labels.1["entries"].as_array().unwrap().len(), 1);
    let range = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"type":"range_counts", "step":60})),
    )
    .await;
    assert_eq!(range.1["counts"][0]["count"], 1);
    assert_eq!(range.1["counts"][0]["values"].as_array().unwrap().len(), 1);
    let bad = crate::tests::call(
        &pool,
        "POST",
        listing,
        ADMIN,
        Some(json!({"type":"range_counts", "step":0})),
    )
    .await;
    assert_eq!(bad.0, 400);
    let by = json!({"type":"counts", "groupBy":{"receiver":true,"outcome":true,"ruleUID":true}});
    let grouped = crate::tests::call(&pool, "POST", listing, ADMIN, Some(by.clone())).await;
    assert_eq!(grouped.0, 200, "{}", grouped.1);
    assert_eq!(
        grouped.1["counts"],
        json!([{"receiver":"ops","outcome":"error","ruleUID":"full","count":1,"values":[]}])
    );
    let counts = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({"type":"counts"}))).await;
    assert_eq!(counts.1["counts"][0]["count"], 1);
    // More attempts than one page of memory would hold, all of them counted.
    let many = sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error)
         SELECT org_id, at, receiver, integration, status, alerts, error
         FROM notification_history, generate_series(1, 10001) WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(many.rows_affected(), 10001);
    let total = crate::tests::call(&pool, "POST", listing, ADMIN, Some(json!({"type":"counts"}))).await;
    assert_eq!(total.1["counts"][0]["count"], 10002, "{}", total.1);
    sqlx::query("DELETE FROM notification_history WHERE id <> $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    // An attempt with an alert one may not see is in no count and names no group.
    sqlx::query(
        "INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error)
         SELECT org_id, at, 'hidden', integration, status,
             alerts || '[{\"status\":\"firing\",\"labels\":{},\"url\":\"/alerting/rules/elsewhere\"}]', error
         FROM notification_history WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let seen = crate::tests::call(&pool, "POST", listing, Some("user"), Some(by)).await;
    assert_eq!(seen.1["counts"][0]["count"], 1, "{}", seen.1);
    assert!(!seen.1.to_string().contains("hidden") && !seen.1.to_string().contains("elsewhere"));
    sqlx::query("DELETE FROM notification_history WHERE id <> $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let visible = crate::tests::call(&pool, "POST", listing, Some("user"), Some(json!({}))).await;
    assert_eq!(visible.0, 200);
    assert_eq!(visible.1["entries"].as_array().unwrap().len(), 1);
    sqlx::query(
        "UPDATE notification_history SET alerts = alerts || $1::jsonb, group_labels = $2, group_key = $3 WHERE id = $4",
    )
    .bind(json!([{"status":"firing","labels":{"secret":"hidden"},"url":"/alerting/rules/missing"}]))
    .bind(json!({"secret":"hidden"}))
    .bind("private-group")
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let mixed = crate::tests::call(&pool, "POST", listing, Some("user"), Some(json!({}))).await;
    assert_eq!(mixed.1["entries"], json!([]));
    let mixed_details = crate::tests::call(&pool, "POST", historian, Some("user"), Some(request.clone())).await;
    assert_eq!(mixed_details.1["alerts"], json!([]));
    let (_, _, html) = send(&pool, "superadmin", "/alerting/notifications", None).await;
    assert!(
        html.contains("Disk &#60;full&#62;") && html.contains("refused by 10.0.0.1"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "superadmin", "/alerting/notifications?outcome=sent", None).await;
    assert!(html.contains("No message matches"));

    let permissions = "/api/folders/infra/permissions";
    api(&pool, "POST", permissions, json!({ "items": [] })).await;
    let hidden_list = crate::tests::call(&pool, "POST", listing, Some("user"), Some(json!({}))).await;
    assert_eq!(hidden_list.0, 200);
    assert_eq!(hidden_list.1["entries"], json!([]));
    let hidden = crate::tests::call(&pool, "POST", historian, Some("user"), Some(request)).await;
    assert_eq!(hidden.0, 200);
    assert_eq!(hidden.1["alerts"], json!([]));
    let (_, _, html) = send(&pool, "user", "/alerting/notifications", None).await;
    assert!(
        html.contains("Nothing was sent") && !html.contains("10.0.0.1"),
        "{html}"
    );
    // Reading rules taken from the basic role: the attempt is in no count and names no group.
    for role in ["Editor", "Admin"] {
        sqlx::query("UPDATE org_member SET role = $1 WHERE account_id = (SELECT id FROM account WHERE email = 'user@example.com')")
            .bind(role)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO basic_role_removed (org_id, role, action)
             SELECT org_id, $1, 'alert.rules:read' FROM notification_history LIMIT 1",
        )
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
        let by = json!({"type":"counts", "groupBy":{"receiver":true,"ruleUID":true}});
        let counts = crate::tests::call(&pool, "POST", listing, Some("user"), Some(by)).await;
        assert_eq!(counts.0, 200, "{role}: {}", counts.1);
        assert_eq!(counts.1["counts"], json!([{"count":0,"values":[]}]), "{role}");
        let entries = crate::tests::call(&pool, "POST", listing, Some("user"), Some(json!({}))).await;
        assert_eq!(entries.1["entries"], json!([]), "{role}");
    }
}

#[sqlx::test]
async fn rules_go_back_to_a_version_and_come_back_after_deletion(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "full", "Disk <full>").await;
    let mut rule = stored(&pool, "full").await.1;
    rule["title"] = json!("Renamed");
    api(&pool, "PUT", &format!("{RULES}/full"), rule).await;

    let path = "/alerting/rules/full/versions";
    let (status, _, html) = send(&pool, "superadmin", path, None).await;
    assert!(
        status == 200 && html.contains("Changed: title") && html.contains("First version"),
        "{html}"
    );
    let (_, _, viewer) = send(&pool, "user", path, None).await;
    assert!(!viewer.contains("name=\"at\""));
    let at = |html: &str| {
        let rest = html.split_once("name=\"at\" value=\"").unwrap().1;
        rest.split_once('"')
            .unwrap()
            .0
            .replace("&#43;", "+")
            .replace('+', "%2B")
    };
    let form = format!("at={}", at(&html));
    assert_eq!(send(&pool, "user", path, Some(&form)).await.0, 403);
    let (status, location, html) = send(&pool, "superadmin", path, Some(&form)).await;
    assert_eq!((status, location.as_str()), (303, "/alerting/rules/full"), "{html}");
    assert_eq!(stored(&pool, "full").await.1["title"], "Disk <full>");

    assert_eq!(send(&pool, "user", "/alerting/deleted", None).await.0, 403);
    let (_, _, html) = send(&pool, "superadmin", "/alerting/deleted", None).await;
    assert!(html.contains("No deleted rule is kept"));
    send(&pool, "superadmin", "/alerting/rules/full/delete", Some("")).await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/deleted", None).await;
    assert!(
        html.contains("Disk &#60;full&#62;") && !html.contains("<full>"),
        "{html}"
    );
    let form = format!("uid=full&at={}", at(&html));
    let (status, location, html) = send(&pool, "superadmin", "/alerting/deleted", Some(&form)).await;
    assert_eq!((status, location.as_str()), (303, "/alerting/rules/full"), "{html}");
    assert_eq!(stored(&pool, "full").await.1["title"], "Disk <full>");
}

#[sqlx::test]
async fn a_rule_file_is_imported_paused_and_mistakes_keep_what_was_typed(pool: PgPool) {
    setup(&pool).await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/import", None).await;
    assert!(html.contains("need a Prometheus or Loki data source"), "{html}");
    assert_eq!(send(&pool, "user", "/alerting/import", None).await.0, 403);
    let source = json!({ "name": "Prom", "uid": "prom", "type": "prometheus", "url": "http://prom:9090" });
    api(&pool, "POST", "/api/datasources", source).await;

    let bad = "source=prom&target=&folder=hosts&file=nonsense%3A+%3Cx%3E";
    let (status, _, html) = send(&pool, "superadmin", "/alerting/import", Some(bad)).await;
    assert!(status == 400 && html.contains("nonsense: &#60;x&#62;"), "{html}");
    let file = "source=prom&target=&folder=hosts&paused=true\
                &file=name%3A+disk%0Arules%3A%0A++-+alert%3A+DiskFull%0A++++expr%3A+up+%3D%3D+0%0A";
    assert_eq!(send(&pool, "user", "/alerting/import", Some(file)).await.0, 403);
    let (status, location, html) = send(&pool, "superadmin", "/alerting/import", Some(file)).await;
    assert_eq!((status, location.as_str()), (303, "/alerting"), "{html}");
    let rules = call(&pool, "GET", RULES, ADMIN, None).await.1;
    assert_eq!(
        (&rules[0]["title"], &rules[0]["isPaused"]),
        (&json!("DiskFull"), &json!(true))
    );
}

#[sqlx::test]
async fn an_unsaved_rule_is_downloaded_and_not_stored(pool: PgPool) {
    setup(&pool).await;
    let (status, _, file) = send(&pool, "superadmin", "/alerting/new", Some(&form("Load", "7", "yaml"))).await;
    assert!(
        status == 200 && file.contains("title: Load") && file.contains("folder: Infra"),
        "{file}"
    );
    assert_eq!(call(&pool, "GET", RULES, ADMIN, None).await.1, json!([]));
}

#[sqlx::test]
async fn rules_of_a_data_source_are_imported_into_a_folder_per_file(pool: PgPool) {
    let ruler = axum::Router::new().route(
        "/api/v1/rules",
        axum::routing::get(|| async {
            axum::Json(json!({ "status": "success", "data": { "groups": [{
                "name": "disk", "file": "/etc/prometheus/hosts.yml", "interval": 120.0,
                "rules": [{ "type": "alerting", "name": "DiskFull", "query": "up == 0", "duration": 300.0,
                    "labels": { "team": "ops" }, "annotations": {} }]
            }] } }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, ruler).await.unwrap() });
    let source = json!({ "name": "Prom", "uid": "prom", "type": "prometheus", "url": url });
    api(&pool, "POST", "/api/datasources", source).await;

    let posted = "source=prom&target=&folder=&file=&paused=true&from=source";
    assert_eq!(send(&pool, "user", "/alerting/import", Some(posted)).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", "/alerting/import", Some(posted)).await;
    assert_eq!(status, 303, "{html}");
    let rule = call(&pool, "GET", RULES, ADMIN, None).await.1[0].clone();
    assert_eq!(
        (&rule["title"], &rule["ruleGroup"]),
        (&json!("DiskFull"), &json!("disk"))
    );
    assert_eq!((&rule["for"], &rule["isPaused"]), (&json!("300s"), &json!(true)));
    let folders = call(&pool, "GET", "/api/folders", ADMIN, None).await.1;
    assert_eq!(folders[0]["title"], "hosts");
}

#[sqlx::test]
async fn an_alertmanager_configuration_is_added_next_to_what_exists(pool: PgPool) {
    let post = async |config: &str| {
        let encoded: String = config.bytes().map(|b| format!("%{b:02X}")).collect();
        let form = format!("label=source&value=am&config={encoded}");
        send(&pool, "superadmin", "/alerting/import/alertmanager", Some(&form)).await
    };
    let good = "
route:
  receiver: hook
  routes:
    - receiver: hook
      matchers: ['severity=\"critical\"']
      mute_time_intervals: [weekend]
receivers:
  - name: hook
    webhook_configs: [{ url: 'http://h/x', http_config: { basic_auth: { username: u, password: s3cret } } }]
time_intervals:
  - name: weekend
    time_intervals: [{ weekdays: [saturday, sunday] }]
";
    let points = "/api/v1/provisioning/contact-points";
    for bad in [
        "route: { receiver: a }\ninhibit_rules: [{}]",
        "receivers: [{ name: a, webhook_configs: [{ url: 'http://h', secret_thing: 1 }] }]",
        // The policy names a receiver that is not there, after the contact point was made.
        "route: { receiver: nobody }\nreceivers: [{ name: a, webhook_configs: [{ url: 'http://h' }] }]",
    ] {
        let (status, _, html) = post(bad).await;
        assert_eq!(status, 400, "{bad}: {html}");
        assert_eq!(call(&pool, "GET", points, ADMIN, None).await.1, json!([]), "{bad}");
    }
    assert_eq!(
        send(
            &pool,
            "user",
            "/alerting/import/alertmanager",
            Some("label=a&value=b&config=x")
        )
        .await
        .0,
        403
    );

    let (status, location, html) = post(good).await;
    assert_eq!((status, location.as_str()), (303, "/alerting/policies"), "{html}");
    let saved = call(&pool, "GET", points, ADMIN, None).await.1;
    assert_eq!(saved[0]["settings"]["password"], "[REDACTED]");
    let tree = call(&pool, "GET", "/api/v1/provisioning/policies", ADMIN, None).await.1;
    assert_eq!(tree["routes"][0]["object_matchers"], json!([["source", "=", "am"]]));
    assert_eq!(
        tree["routes"][0]["routes"][0]["object_matchers"],
        json!([["severity", "=", "critical"]])
    );
    // Again, under other names, so that nothing is overwritten.
    assert_eq!(post(good).await.0, 303);
    let saved = call(&pool, "GET", points, ADMIN, None).await.1;
    let names: Vec<&str> = saved
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(names, ["hook", "hook_am"]);
    let tree = call(&pool, "GET", "/api/v1/provisioning/policies", ADMIN, None).await.1;
    let inner = &tree["routes"][0]["routes"][0];
    assert_eq!(tree["routes"][0]["receiver"], "hook_am", "{tree}");
    assert_eq!(inner["mute_time_intervals"], json!(["weekend_am"]), "{tree}");
}

/// A Mimir that knows one group, and writes down what it is asked.
async fn mimir() -> (String, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let app = axum::Router::new().fallback(move |method: axum::http::Method, uri: axum::http::Uri, body: String| {
        log.lock().unwrap().push(format!("{method} {} {body}", uri.path()));
        async move {
            const GROUP: &str = "name: cpu\nrules:\n- alert: Hot\n  expr: up == 0\n";
            match uri.path() {
                "/config/v1/rules" => "infra:\n- name: cpu\n  rules:\n  - alert: Hot\n    expr: up == 0\n",
                "/config/v1/rules/infra/cpu" => GROUP,
                "/api/v1/rules" => {
                    r#"{"status":"success","data":{"groups":[{"name":"cpu","file":"infra",
                    "rules":[{"name":"Hot","query":"up == 0","type":"alerting","state":"firing"}]}]}}"#
                }
                _ => "",
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, asked)
}

#[sqlx::test]
async fn rules_of_a_source_are_listed_changed_and_deleted(pool: PgPool) {
    let (url, asked) = mimir().await;
    let source = json!({ "name": "Mimir", "uid": "mimir", "type": "prometheus", "access": "proxy", "url": url });
    call(&pool, "POST", "/api/datasources", ADMIN, Some(source)).await;
    let rules = "/api/ruler/mimir/api/v1/rules";
    let found = call(&pool, "GET", rules, ADMIN, None).await;
    assert_eq!(found.1["infra"][0]["rules"][0]["alert"], "Hot", "{found:?}");
    let group = json!({ "name": "disk", "rules": [{ "alert": "Full", "expr": "full == 1" }] });
    let path = format!("{rules}/infra");
    assert_eq!(
        call(&pool, "POST", &path, Some("user"), Some(group.clone())).await.0,
        403
    );
    assert_eq!(call(&pool, "POST", &path, ADMIN, Some(group)).await.0, 202);
    let empty = json!({ "name": "disk" });
    assert_eq!(call(&pool, "POST", &path, ADMIN, Some(empty)).await.0, 400);
    assert_eq!(call(&pool, "DELETE", &format!("{path}/cpu"), ADMIN, None).await.0, 202);
    let seen = asked.lock().unwrap().join("\n");
    assert!(seen.contains("POST /config/v1/rules/infra name: disk"), "{seen}");
    assert!(seen.contains("DELETE /config/v1/rules/infra/cpu"), "{seen}");

    let (_, _, html) = send(&pool, "user", "/alerting/sources", None).await;
    let view = "/alerting/mimir/namespaces/infra/groups/cpu/view";
    assert!(html.contains(view), "{html}");
    let (_, _, html) = send(&pool, "user", view, None).await;
    assert!(html.contains("up == 0") && !html.contains("/cpu/edit"), "{html}");
    let edit = "/alerting/mimir/namespaces/infra/groups/cpu/edit";
    assert_eq!(send(&pool, "user", edit, None).await.0, 403);
    let (_, _, html) = send(&pool, "superadmin", edit, None).await;
    assert!(html.contains("alert: Hot"), "{html}");
    asked.lock().unwrap().clear();
    let renamed = "yaml=name%3A+memory%0Arules%3A%0A-+alert%3A+Low%0A++expr%3A+free+%3C+1%0A";
    let (status, _, html) = send(&pool, "superadmin", edit, Some(renamed)).await;
    assert_eq!(status, 303, "{html}");
    let seen = asked.lock().unwrap().join("\n");
    assert!(seen.contains("POST /config/v1/rules/infra name: memory"), "{seen}");
    assert!(seen.contains("DELETE /config/v1/rules/infra/cpu"), "{seen}");
}

#[sqlx::test]
async fn oauth2_takes_the_api_shape_and_a_proxy(pool: PgPool) {
    let api_path = "/api/v1/provisioning/contact-points";
    let point = |proxy: &str| {
        json!({ "name": "api", "type": "webhook", "settings": { "url": "https://hooks.example/y", "http_config": {
            "oauth2": { "client_id": "id", "client_secret": "oauth-secret", "token_url": "https://id.example/token",
                "proxy_config": { "proxy_url": proxy, "no_proxy": "example.com" } } } } })
    };
    let bad = call(
        &pool,
        "POST",
        api_path,
        ADMIN,
        Some(point("http://me:pw@proxy.example")),
    )
    .await;
    assert_eq!(bad.0, 400, "{}", bad.1);
    let (status, made) = call(&pool, "POST", api_path, ADMIN, Some(point("http://proxy.example:3128"))).await;
    assert_eq!(status, 202, "{made}");
    assert_eq!(made["settings"]["oauth2"]["proxy_config"]["no_proxy"], "example.com");
    assert_eq!(made["settings"]["oauth2.client_secret"], "[REDACTED]");
    // A new proxy would be handed the stored secret.
    let mut moved = made.clone();
    moved["settings"]["oauth2"]["proxy_config"]["proxy_url"] = json!("http://other.example:3128");
    let path = format!("{api_path}/{}", made["uid"].as_str().unwrap());
    assert_eq!(call(&pool, "PUT", &path, ADMIN, Some(moved)).await.0, 400);
}

#[sqlx::test]
async fn a_rule_is_tested_on_past_data_started_from_a_panel_and_filtered(pool: PgPool) {
    setup(&pool).await;
    let posted = form("Load", "0", "backtest");
    let (status, _, html) = send(&pool, "superadmin", "/alerting/new", Some(&posted)).await;
    assert!(status == 200 && html.contains("Pending to Firing"), "{html}");
    assert_eq!(call(&pool, "GET", RULES, ADMIN, None).await.1, json!([]));

    let board = json!({ "dashboard": { "uid": "d1", "title": "Hosts", "panels": [{ "id": 4, "title": "CPU load",
        "type": "timeseries", "datasource": { "uid": "test" }, "targets": [{ "refId": "A", "stringInput": "7,8" }] }] } });
    api(&pool, "POST", "/api/dashboards/db", board).await;
    let (status, _, html) = send(&pool, "superadmin", "/alerting/new?dashboard=d1&panel=4", None).await;
    assert!(
        status == 200 && html.contains("value=\"CPU load\"") && html.contains("7,8"),
        "{html}"
    );

    let saved = form("Fresh", "0", "save").replace("folder=infra", "folder=&new_folder=Night");
    let (status, _, html) = send(&pool, "superadmin", "/alerting/new", Some(&saved)).await;
    assert_eq!(status, 303, "{html}");
    let (_, _, html) = send(&pool, "superadmin", "/alerting?kind=alerting", None).await;
    assert!(html.contains("Night / disk") && html.contains("Fresh"), "{html}");
    let (_, _, html) = send(&pool, "superadmin", "/alerting?kind=recording", None).await;
    assert!(!html.contains("Night / disk"), "{html}");
}

#[sqlx::test]
async fn the_configuration_of_a_mimir_alertmanager_is_edited_without_showing_secrets(pool: PgPool) {
    let stored = std::sync::Arc::new(std::sync::Mutex::new(String::from(
        "alertmanager_config: |\n  global: { smtp_auth_password: hunter2 }\n  route: { receiver: a }\n  receivers: [{ name: a }]\n",
    )));
    let kept = stored.clone();
    let app = axum::Router::new().fallback(move |method: axum::http::Method, body: String| {
        let mut stored = kept.lock().unwrap();
        if method == axum::http::Method::POST {
            *stored = body;
        }
        let answer = stored.clone();
        async move { answer }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let am = json!({ "name": "AM", "uid": "am", "type": "alertmanager", "access": "proxy", "url": url,
        "jsonData": { "implementation": "mimir" } });
    api(&pool, "POST", "/api/datasources", am).await;

    let path = "/alerting/admin/config/am";
    let (status, _, html) = send(&pool, "superadmin", path, None).await;
    assert!(
        status == 200 && html.contains("leave empty to keep") && !html.contains("hunter2"),
        "{html}"
    );
    let global = "part=global&smtp_from=a%40b.test&smtp_auth_password=";
    assert_eq!(send(&pool, "superadmin", path, Some(global)).await.0, 303);
    let jira = "part=jira&name=a&api_url=https%3A%2F%2Fj.test&project=OPS&issue_type=Bug&user=u&token=t0k";
    assert_eq!(send(&pool, "superadmin", path, Some(jira)).await.0, 303);
    let now = stored.lock().unwrap().clone();
    for part in ["hunter2", "a@b.test", "jira_configs", "t0k"] {
        assert!(now.contains(part), "{part}: {now}");
    }
    // The stored token is not sent to another address.
    let moved = "part=jira&name=a&api_url=https%3A%2F%2Fother.test&project=OPS&issue_type=Bug&token=";
    assert_eq!(send(&pool, "superadmin", path, Some(moved)).await.0, 400);
    assert_eq!(send(&pool, "user", path, None).await.0, 403);
}

#[sqlx::test]
async fn a_group_is_made_to_run_one_rule_after_another(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "one", "One").await;
    let posted = "folder=infra&group=disk&action=sequence&on=true";
    assert_eq!(send(&pool, "superadmin", "/alerting/groups", Some(posted)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/alerting/groups", None).await;
    assert!(html.contains("recording rules first"), "{html}");
    crate::alerting::evaluator::tick(&pool, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(send(&pool, "user", "/alerting/groups", Some(posted)).await.0, 403);
}

#[sqlx::test]
async fn a_rule_without_the_required_labels_is_refused(pool: PgPool) {
    setup(&pool).await;
    let path = "/alerting/requirements";
    let posted = "labels=team&annotations=summary";
    assert_eq!(send(&pool, "superadmin", path, Some(posted)).await.0, 303);
    let bare = form("Bare", "0", "save").replace("labels=team%3Ddb&", "labels=&");
    let (status, _, html) = send(&pool, "superadmin", "/alerting/new", Some(&bare)).await;
    assert!(status == 400 && html.contains("need the label team"), "{html}");
    let full = form("Full", "0", "save");
    assert_eq!(send(&pool, "superadmin", "/alerting/new", Some(&full)).await.0, 303);
    assert_eq!(send(&pool, "user", path, None).await.0, 403);
}

#[sqlx::test]
async fn a_rule_names_the_policy_tree_its_alerts_go_through(pool: PgPool) {
    setup(&pool).await;
    for name in ["main", "own"] {
        let contact = json!({ "name": name, "type": "webhook", "settings": { "url": "http://x.test" } });
        api(&pool, "POST", "/api/v1/provisioning/contact-points", contact).await;
    }
    api(
        &pool,
        "PUT",
        "/api/v1/provisioning/policies",
        json!({ "receiver": "main" }),
    )
    .await;
    let add = "action=add&new_tree=db";
    assert_eq!(
        send(&pool, "superadmin", "/alerting/policies/change", Some(add))
            .await
            .0,
        303
    );
    let path = "/api/v1/provisioning/policy-trees/db";
    api(&pool, "PUT", path, json!({ "receiver": "own" })).await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/policies?tree=db", None).await;
    assert!(html.contains("Delete tree") && html.contains("own"), "{html}");

    let posted = form("Load", "0", "save")
        .replace("receiver=&", "receiver=&tree=db&")
        .replace("pending=1m", "pending=0s");
    assert_eq!(send(&pool, "superadmin", "/alerting/new", Some(&posted)).await.0, 303);
    let rules = call(&pool, "GET", RULES, ADMIN, None).await.1;
    assert_eq!(rules[0]["notification_settings"], json!({ "policy": "db" }));
    crate::alerting::evaluator::tick(&pool, chrono::Utc::now())
        .await
        .unwrap();
    let found = call(
        &pool,
        "GET",
        "/api/alertmanager/grafana/api/v2/alerts/groups",
        ADMIN,
        None,
    )
    .await
    .1;
    assert_eq!(found[0]["receiver"]["name"], "own", "{found}");

    assert_eq!(call(&pool, "DELETE", path, ADMIN, None).await.0, 409);
    assert_eq!(send(&pool, "user", "/alerting/policies/change", Some(add)).await.0, 403);
}

#[sqlx::test]
async fn an_alertmanager_configuration_is_imported_through_the_conversion_api(pool: PgPool) {
    let config = "route: { receiver: team }\nreceivers: [{ name: team, webhook_configs: [{ url: 'http://x.test' }] }]";
    let body = json!({ "alertmanager_config": config });
    let path = "/api/convert/api/v1/alerts";
    // Without a matcher or a name there is nothing to pick the policy by.
    assert_eq!(call(&pool, "POST", path, ADMIN, Some(body.clone())).await.0, 400);
    let request = json!({ "alertmanager_config": config, "template_files": { "a": "b" } });
    assert_eq!(call(&pool, "POST", path, ADMIN, Some(request)).await.0, 400);
}

#[sqlx::test]
async fn earlier_notification_settings_are_listed_and_restored(pool: PgPool) {
    let timings = "/api/v1/provisioning/mute-timings";
    for name in ["nights", "weekends"] {
        api(
            &pool,
            "POST",
            timings,
            json!({ "name": name, "time_intervals": [{ "weekdays": ["monday"] }] }),
        )
        .await;
    }
    let path = "/api/alertmanager/grafana/config/history";
    let found = call(&pool, "GET", path, ADMIN, None).await.1;
    assert_eq!(found.as_array().map(Vec::len), Some(2), "{found}");
    let first = found[1]["id"].as_i64().unwrap();
    api(&pool, "POST", &format!("{path}/{first}/_activate"), Value::Null).await;
    let names = call(&pool, "GET", timings, ADMIN, None).await.1;
    assert_eq!(
        (names.as_array().map(Vec::len), &names[0]["name"]),
        (Some(1), &json!("nights"))
    );
    let (status, _, html) = send(&pool, "superadmin", "/alerting/config-history", None).await;
    assert!(status == 200 && html.contains("Current"), "{html}");
}

#[sqlx::test]
async fn data_source_switches_start_from_the_server_settings(pool: PgPool) {
    let prom = json!({ "name": "Prom", "uid": "prom", "type": "prometheus", "access": "proxy", "url": "http://127.0.0.1:9",
            "jsonData": { "alertmanagerUid": "am" } });
    api(&pool, "POST", "/api/datasources", prom).await;
    let am =
        json!({ "name": "Pager", "uid": "am", "type": "alertmanager", "access": "proxy", "url": "http://127.0.0.1:9" });
    api(&pool, "POST", "/api/datasources", am).await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/sources", None).await;
    assert!(
        html.contains("/sources/edit/am\"") && html.contains(">Pager</a>"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "superadmin", "/sources/edit/prom", None).await;
    assert!(html.contains("name=\"manageAlerts\" checked"), "{html}");
    sqlx::query(
        "INSERT INTO server_setting (key, value) VALUES ('datasources.default_manage_alerts_ui_toggle', 'false')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_, _, html) = send(&pool, "superadmin", "/sources/edit/prom", None).await;
    assert!(html.contains("name=\"manageAlerts\">"), "{html}");
    let (_, _, html) = send(&pool, "superadmin", "/alerting/sources", None).await;
    assert!(!html.contains(">Prom<"), "{html}");
}

#[sqlx::test]
async fn a_key_rotation_leaves_no_settings_sealed_with_the_old_key(pool: PgPool) {
    let contacts = "/api/v1/provisioning/contact-points";
    let hook = json!({ "name": "hook", "type": "webhook", "settings": { "url": "http://x.test", "password": "p" } });
    api(&pool, "POST", contacts, hook).await;
    let timing = json!({ "name": "nights", "time_intervals": [{ "weekdays": ["monday"] }] });
    api(&pool, "POST", "/api/v1/provisioning/mute-timings", timing).await;
    let count = "SELECT count(*) FROM alert_configuration_history";
    let before: i64 = sqlx::query_scalar(count).fetch_one(&pool).await.unwrap();
    assert_eq!(before, 2);
    // The key the tests seal with.
    let current = "test-key-test-key-test-key-test-key";
    crate::data::rotate_key(&pool, current, &"n".repeat(40)).await.unwrap();
    let after: i64 = sqlx::query_scalar(count).fetch_one(&pool).await.unwrap();
    assert_eq!(after, 1);
}

#[sqlx::test]
async fn saving_a_form_unchanged_keeps_what_it_cannot_show(pool: PgPool) {
    let contacts = "/api/v1/provisioning/contact-points";
    let settings = json!({ "url": "http://hook.test", "maxAlerts": 3, "title": "a\nb", "kept": { "a": 1 } });
    api(
        &pool,
        "POST",
        contacts,
        json!({ "uid": "hook", "name": "ops", "type": "webhook", "settings": settings }),
    )
    .await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/contacts/hook", None).await;
    assert!(html.contains("<textarea class=\"textarea\" id=\"s_title\""), "{html}");
    let form = "kind=webhook&name=ops&s_url=http%3A%2F%2Fhook.test&s_maxAlerts=3&s_title=a%0D%0Ab";
    let (status, _, html) = send(&pool, "superadmin", "/alerting/contacts/hook", Some(form)).await;
    assert_eq!(status, 303, "{html}");
    assert_eq!(
        call(&pool, "GET", contacts, ADMIN, None).await.1[0]["settings"],
        settings
    );

    // The top policy's form shows no timings.
    let timings = "/api/v1/provisioning/mute-timings";
    let nights = json!({ "name": "nights", "time_intervals": [{}, { "weekdays": ["monday"] }] });
    api(&pool, "POST", timings, nights).await;
    let tree = "/api/v1/provisioning/policies";
    api(
        &pool,
        "PUT",
        tree,
        json!({ "receiver": "ops", "mute_time_intervals": ["nights"] }),
    )
    .await;
    let (_, _, html) = send(&pool, "superadmin", "/alerting/policies/edit?at=", None).await;
    let version = html.split("name=\"version\" value=\"").nth(1).unwrap();
    let version = version.split('"').next().unwrap();
    let form = format!("version={version}&at=&receiver=ops&group_by=&wait=&interval=&repeat=2h");
    let (status, _, html) = send(&pool, "superadmin", "/alerting/policies/edit", Some(&form)).await;
    assert_eq!(status, 303, "{html}");
    let saved = call(&pool, "GET", tree, ADMIN, None).await.1;
    assert_eq!(saved["mute_time_intervals"], json!(["nights"]), "{saved}");

    // An interval without any limit mutes always, and is not an empty box to drop.
    let path = "/alerting/mute-timings/edit";
    let (_, _, html) = send(&pool, "superadmin", "/alerting/mute-timings/edit?name=nights", None).await;
    assert!(html.contains("name=\"always0\"") && !html.contains("name=\"always1\""));
    let form = "stored=nights&always0=1&times0=&times1=&weekdays1=monday&times2=";
    let (status, _, html) = send(&pool, "superadmin", path, Some(form)).await;
    assert_eq!(status, 303, "{html}");
    let saved = call(&pool, "GET", timings, ADMIN, None).await.1[0].clone();
    assert_eq!(saved["time_intervals"].as_array().unwrap().len(), 2, "{saved}");

    // A text area swallows one leading line break, so the page adds one of its own.
    let new = "stored=&version=&name=lead&body=%0D%0Ax";
    assert_eq!(
        send(&pool, "superadmin", "/alerting/templates/edit", Some(new)).await.0,
        303
    );
    let (_, _, html) = send(&pool, "superadmin", "/alerting/templates/edit?name=lead", None).await;
    assert!(html.contains("spellcheck=\"false\">\n\nx</textarea>"), "{html}");
}

#[sqlx::test]
async fn pages_leave_what_provisioning_made_alone(pool: PgPool) {
    let timing = json!({ "name": "nights", "time_intervals": [{ "weekdays": ["monday"] }] });
    let timings = "/api/v1/provisioning/mute-timings";
    assert_eq!(call(&pool, "POST", timings, ADMIN, Some(timing)).await.0, 201);
    let delete = "/alerting/mute-timings/delete?name=nights";
    let (status, _, html) = send(&pool, "superadmin", delete, Some("")).await;
    assert_eq!(status, 403, "{html}");
    let kept = call(&pool, "GET", &format!("{timings}/nights"), ADMIN, None).await.1;
    assert_eq!(kept["provenance"], "api");
}

#[sqlx::test]
async fn an_imported_route_cannot_be_changed_on_the_pages(pool: PgPool) {
    setup(&pool).await;
    let hook = json!({ "uid": "hook", "name": "ops", "type": "webhook", "settings": { "url": "http://h" } });
    api(&pool, "POST", "/api/v1/provisioning/contact-points", hook).await;
    let tree = json!({ "receiver": "ops", "routes": [
        { "receiver": "ops", "object_matchers": [["from", "=", "file"]] },
        { "receiver": "ops", "object_matchers": [["team", "=", "db"]] }] });
    api(&pool, "PUT", "/api/v1/provisioning/policies", tree).await;
    sqlx::query("INSERT INTO alert_provenance (org_id, kind, key, provenance) VALUES (1, 'route', 'from=file', 'converted_prometheus')")
        .execute(&pool)
        .await
        .unwrap();
    let (_, _, html) = send(&pool, "superadmin", "/alerting/policies", None).await;
    let version = html
        .split("name=\"version\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    let change = |action: &str| format!("tree=&version={version}&action={action}");
    for action in ["delete&at=0", "reset"] {
        let (status, _, html) = send(&pool, "superadmin", "/alerting/policies/change", Some(&change(action))).await;
        assert_eq!(status, 403, "{action}: {html}");
    }
    let (status, _, html) = send(
        &pool,
        "superadmin",
        "/alerting/policies/change",
        Some(&change("delete&at=1")),
    )
    .await;
    assert_eq!(status, 303, "{html}");
}

#[sqlx::test]
async fn policy_search_filters_matchers_and_receivers(pool: PgPool) {
    api(
        &pool,
        "PUT",
        "/api/v1/provisioning/policies",
        json!({
            "receiver": "default",
            "routes": [
                {"receiver": "default", "object_matchers": [["team", "=", "database"]]},
                {"receiver": "default", "object_matchers": [["team", "=", "frontend"]]}
            ]
        }),
    )
    .await;
    let (status, _, html) = send(&pool, "user", "/alerting/policies?q=DATABASE", None).await;
    assert_eq!(status, 200);
    assert!(html.contains("database"));
    assert!(!html.contains("frontend"));
}

#[sqlx::test]
async fn notification_history_can_be_filtered_to_one_rule(pool: PgPool) {
    setup(&pool).await;
    add(&pool, "full", "Disk full").await;
    add(&pool, "lag", "Replica lag").await;
    sqlx::query("INSERT INTO notification_history (org_id, at, receiver, integration, status, alerts, error) VALUES (1, now(), 'ops', 'hook', 'firing', $1, '')")
        .bind(json!([
            {"status": "firing", "labels": {"alertname": "Disk full"}, "url": "/alerting/rules/full"},
            {"status": "firing", "labels": {"alertname": "Replica lag"}, "url": "/alerting/rules/lag"}
        ]))
        .execute(&pool).await.unwrap();
    let (status, history) = call(&pool, "GET", "/api/v1/notifications/history?rule=full", ADMIN, None).await;
    assert_eq!(status, 200);
    assert_eq!(history[0]["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(history[0]["alerts"][0]["labels"]["alertname"], "Disk full");
}
