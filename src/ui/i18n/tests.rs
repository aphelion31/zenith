use serde_json::json;
use sqlx::PgPool;

use super::{Catalogue, category, detected, html::rewrite, language};
use crate::tests::call;
use crate::ui::dashboards::tests::{save, send};

fn words() -> Catalogue {
    Catalogue::read(
        "Alerts\tPeringatan\nValue\tNilai\nSave\tSimpan\nDelete {}\tHapus {}\n{} of {}\t{2}: {1}\nName\t<b>\n# script\nUp\tAtas\n",
    )
}

#[test]
fn only_texts_people_read_are_translated() {
    let page = r#"<html lang="en"><body title="Alerts"><h1> Alerts </h1><p>Delete Alerts</p><p>2 of 5</p>
<a href="/Alerts" class="Alerts" data-x="Save">Save</a><input type="submit" value="Save"><input value="Save" placeholder="Value">
<h2 translate="no">Alerts</h2><div translate="no" title="Alerts"><span>Value</span></div><table><tr><td>Value <button>Save</button></td></tr></table>
<script>"<p>Alerts</p>"</script><textarea>Alerts</textarea><pre><b>Value</b></pre><svg><text>Value</text><title>Value</title></svg><!-- <p>Save</p> --><p>Name</p></body></html>"#;
    let out = rewrite(page, "id-ID", &words());
    for kept in [
        r#"<a href="/Alerts" class="Alerts" data-x="Save">Simpan</a>"#,
        r#"<input type="submit" value="Simpan"><input value="Save" placeholder="Nilai">"#,
        r#"<h2 translate="no">Alerts</h2><div translate="no" title="Alerts"><span>Value</span></div>"#,
        "<td>Value <button>Simpan</button></td>",
        r#"<script>"<p>Alerts</p>"</script><textarea>Alerts</textarea><pre><b>Value</b></pre>"#,
        "<svg><text>Value</text><title>Value</title></svg><!-- <p>Save</p> -->",
        r#"<body title="Peringatan"><h1> Peringatan </h1><p>Hapus Alerts</p><p>5: 2</p>"#,
        // A translation is text too.
        "<p>&#60;b&#62;</p>",
        r#"<html lang="id-ID" data-words="{&#34;Up&#34;:&#34;Atas&#34;}">"#,
    ] {
        assert!(out.contains(kept), "{kept}\n{out}");
    }
}

#[test]
fn values_stay_escaped() {
    let out = rewrite("<p>Delete &#60;img src=x&#62;</p>", "id-ID", &words());
    assert_eq!(out, "<p>Hapus &#60;img src=x&#62;</p>");
}

#[test]
fn the_browser_is_matched_by_weight_then_order() {
    let tag = |header| detected(header).map(|l| l.tag);
    assert_eq!(tag("ga-IE, id;q=0.8, en;q=0.5"), Some("id-ID"));
    assert_eq!(tag("id;q=0.3, en-GB"), Some("en-US"));
    assert_eq!(tag("ga, de-AT"), Some("de-DE"));
    assert_eq!(tag("ga, es-AR"), Some("es-ES"));
    assert_eq!(tag("ga, mt"), None);
    assert_eq!(tag("zh-CN"), Some("zh-Hans"));
    assert_eq!(tag("zh"), Some("zh-Hans"));
    assert!(language("zh-TW").is_none());
    assert!(language("zh-Hant").is_none());
}

#[test]
fn every_translation_keeps_its_values() {
    let catalogues = [
        include_str!("de-DE.tsv"),
        include_str!("id-ID.tsv"),
        include_str!("es-ES.tsv"),
        include_str!("fr-FR.tsv"),
        include_str!("pt-BR.tsv"),
        include_str!("ja-JP.tsv"),
        include_str!("zh-Hans.tsv"),
    ];
    for line in catalogues
        .iter()
        .flat_map(|c| c.lines())
        .filter(|l| !l.starts_with('#'))
    {
        let (from, to) = line.split_once('\t').unwrap_or_else(|| panic!("no tab: {line}"));
        // `{1}` to `{9}` may stand where the order of the values changes.
        let slots =
            |s: &str| s.matches("{}").count() + (1..10).map(|n| s.matches(&format!("{{{n}}}")).count()).sum::<usize>();
        assert_eq!(slots(from), slots(to), "{line}");
    }
}

#[sqlx::test]
async fn the_preference_then_team_then_org_then_server_chooses(pool: PgPool) {
    let page = async || send(&pool, "superadmin", "/dashboards", None).await.2;
    let english = page().await;
    assert!(
        english.contains("<html lang=\"en\"") && english.contains("No dashboards here yet"),
        "{english}"
    );

    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('users.default_language', 'id-ID')")
        .execute(&pool)
        .await
        .unwrap();
    assert!(page().await.contains("Belum ada dashboard di sini."));

    let put = async |path: &str, language: &str| {
        let body = json!({ "language": language });
        let (status, out) = call(&pool, "PATCH", path, Some("superadmin"), Some(body)).await;
        assert_eq!(status, 200, "{out}");
    };
    put("/api/org/preferences", "en-US").await;
    assert!(page().await.contains("No dashboards here yet"));

    let (status, team) = call(
        &pool,
        "POST",
        "/api/teams",
        Some("superadmin"),
        Some(json!({ "name": "Ops" })),
    )
    .await;
    assert_eq!(status, 200, "{team}");
    let team = team["teamId"].as_i64().unwrap();
    let me: i64 = sqlx::query_scalar("SELECT id FROM account WHERE email = 'superadmin@example.com'")
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO team_member (org_id, team_id, account_id, permission)
         SELECT org_id, id, $2, 0 FROM team WHERE id = $1 ON CONFLICT DO NOTHING",
    )
    .bind(team)
    .bind(me)
    .execute(&pool)
    .await
    .unwrap();
    put(&format!("/api/teams/{team}/preferences"), "id-ID").await;
    assert!(page().await.contains("Belum ada dashboard di sini."));

    put("/api/user/preferences", "en-US").await;
    assert!(page().await.contains("No dashboards here yet"));
}

#[sqlx::test]
async fn what_people_wrote_is_never_translated(pool: PgPool) {
    let body = json!({ "name": "Test data", "uid": "test", "type": "testdata", "isDefault": true });
    let (status, out) = call(&pool, "POST", "/api/datasources", Some("superadmin"), Some(body)).await;
    assert_eq!(status, 200, "{out}");
    save(
        &pool,
        json!({ "uid": "al", "title": "Alerts", "panels": [{
            "id": 1, "type": "timeseries", "title": "Value", "gridPos": { "x": 0, "y": 0, "w": 12, "h": 8 },
            "targets": [{ "refId": "A", "scenarioId": "csv_metric_values", "stringInput": "1,2", "alias": "Value" }] }] }),
    )
    .await;
    let form = "theme=&language=id-ID&timezone=&weekStart=&home=";
    let (status, _, out) = send(&pool, "superadmin", "/profile", Some(form)).await;
    assert_eq!(status, 303, "{out}");

    let (_, _, list) = send(&pool, "superadmin", "/dashboards", None).await;
    assert!(
        list.contains("translate=\"no\">Alerts</a>") && list.contains("lang=\"id-ID\""),
        "{list}"
    );
    let (_, _, board) = send(&pool, "superadmin", "/d/al", None).await;
    assert!(board.contains("<h1 translate=\"no\">Alerts</h1>"), "{board}");
    assert!(board.contains(">Value<") && !board.contains(">Nilai<"), "{board}");
    // The API answers as before.
    let (_, stored) = call(&pool, "GET", "/api/dashboards/uid/al", Some("superadmin"), None).await;
    assert_eq!(stored["dashboard"]["title"], "Alerts");
}

#[test]
fn a_count_takes_the_plural_form_of_its_language() {
    let german = Catalogue::read(include_str!("de-DE.tsv"));
    let say = |n| rewrite(&format!("<p>Every {n} minutes</p>"), "de-DE", &german);
    assert_eq!(say(1), "<p>Jede 1 Minute</p>");
    assert_ne!(say(2), "<p>Jede 2 Minute</p>");
    assert_eq!(category("zero-one", 0), Some("one"));
    assert_eq!(category("east-slavic", 21), Some("one"));
    assert_eq!(category("east-slavic", 12), Some("many"));
    assert_eq!(category("polish", 22), Some("few"));
    assert_eq!(category("polish", 21), Some("many"));
    assert_eq!(category("czech", 5), None);
}

#[test]
fn values_get_the_decimal_mark_of_the_language() {
    let page = r#"<p><strong translate="no" data-num>-1.5 MB</strong><td data-num>10.0.0.1</td><span>2.5</span></p>"#;
    let german = rewrite(page, "de-DE", &words());
    assert!(
        german.contains(">-1,5 MB<") && german.contains(">10.0.0.1<") && german.contains(">2.5<"),
        "{german}"
    );
    assert!(rewrite(page, "ja-JP", &words()).contains(">-1.5 MB<"));
}
