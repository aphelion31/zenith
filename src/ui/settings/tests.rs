//! Dashboard settings through the full router.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    tests::call,
    ui::dashboards::tests::{save, send},
};

const PAGE: &str = "/dashboard/settings/s";

async fn stored(pool: &PgPool) -> Value {
    call(pool, "GET", "/api/dashboards/uid/s", Some("superadmin"), None)
        .await
        .1["dashboard"]
        .clone()
}

async fn post(pool: &PgPool, form: &str) -> (u16, String) {
    let (status, _, html) = send(pool, "superadmin", PAGE, Some(form)).await;
    (status, html)
}

#[sqlx::test]
async fn settings_save_new_versions_that_can_be_compared_and_restored(pool: PgPool) {
    save(
        &pool,
        json!({ "uid": "s", "title": "Before", "schemaVersion": 39,
                "annotations": { "list": [{ "name": "Kept", "enable": true, "other": 1 }] } }),
    )
    .await;
    let (status, html) = post(
        &pool,
        "tab=general&version=1&title=After&tags=a%2C+b&time.from=now-1h&time.to=now",
    )
    .await;
    assert_eq!(status, 303, "{html}");
    let board = stored(&pool).await;
    assert_eq!(
        (&board["title"], &board["tags"], &board["time"]["from"]),
        (&json!("After"), &json!(["a", "b"]), &json!("now-1h"))
    );
    // The same form again was filled from an old version.
    let (status, html) = post(&pool, "tab=general&version=1&title=Third").await;
    assert!(status >= 400 && html.contains("role=\"alert\""), "{status}");

    let form = "tab=variables&version=2&item=new&action=save&name=host&type=custom&query=a%2Cb&multi=true&sort=1";
    assert_eq!(post(&pool, form).await.0, 303);
    let variable = stored(&pool).await["templating"]["list"][0].clone();
    assert_eq!(
        variable,
        json!({ "name": "host", "type": "custom", "query": "a,b", "multi": true, "sort": 1 })
    );
    assert_eq!(
        post(&pool, "tab=variables&version=3&item=new&action=save&name=host")
            .await
            .0,
        400
    );
    assert_eq!(
        post(&pool, "tab=variables&version=3&item=new&action=save&name=a+b")
            .await
            .0,
        400
    );

    // Editing keeps what the form does not show.
    let form = "tab=annotations&version=3&item=0&action=save&name=Renamed&enable=true";
    assert_eq!(post(&pool, form).await.0, 303);
    let note = stored(&pool).await["annotations"]["list"][0].clone();
    assert_eq!(note, json!({ "name": "Renamed", "enable": true, "other": 1 }));

    let form = "tab=links&version=4&item=new&action=save&title=Docs&type=link&url=%2Fdocs";
    assert_eq!(post(&pool, form).await.0, 303);
    assert_eq!(post(&pool, "tab=links&version=5&item=0&action=delete").await.0, 303);
    assert_eq!(stored(&pool).await["links"], json!([]));

    assert_eq!(post(&pool, "tab=json&version=6&json=%5B%5D").await.0, 400);
    let form = "tab=json&version=6&json=%7B%22title%22%3A%22From+JSON%22%2C%22uid%22%3A%22stolen%22%7D";
    assert_eq!(post(&pool, form).await.0, 303);
    assert_eq!(stored(&pool).await["title"], "From JSON");

    let (status, _, html) = send(&pool, "superadmin", &format!("{PAGE}?tab=versions&from=1"), None).await;
    assert!(
        status == 200 && html.contains("/title") && html.contains("Before"),
        "{html}"
    );
    assert_eq!(post(&pool, "tab=versions&restore=1").await.0, 303);
    assert_eq!(stored(&pool).await["title"], "Before");

    for tab in ["general", "variables", "annotations&item=0", "links&item=new", "json"] {
        let (status, _, _) = send(&pool, "superadmin", &format!("{PAGE}?tab={tab}"), None).await;
        assert_eq!(status, 200, "{tab}");
    }
    assert_eq!(send(&pool, "user", PAGE, None).await.0, 403);
    assert_eq!(send(&pool, "user", PAGE, Some("tab=versions&restore=1")).await.0, 403);
}

#[sqlx::test]
async fn a_refused_save_shows_what_was_typed(pool: PgPool) {
    save(&pool, json!({ "uid": "s", "title": "Stored" })).await;
    let (status, html) = post(&pool, "tab=json&version=1&json=%7Bnot+json+typed").await;
    assert!(status == 400 && html.contains("{not json typed"), "{html}");
    let form = "tab=variables&version=1&item=new&action=save&name=a+b&type=custom&query=typed-list";
    let (status, html) = post(&pool, form).await;
    assert!(
        status == 400 && html.contains("value=\"a b\"") && html.contains("typed-list"),
        "{html}"
    );
    assert_eq!(post(&pool, "tab=general&version=1&title=Second").await.0, 303);
    let (status, html) = post(&pool, "tab=general&version=1&title=Mine+typed").await;
    assert!(
        status >= 400 && html.contains("Mine typed") && html.contains("saved meanwhile"),
        "{html}"
    );
    // Only a data source that exists and may be queried can be picked.
    let form = "tab=variables&version=2&item=new&action=save&name=v&datasource=gone";
    assert_eq!(post(&pool, form).await.0, 400);
}

#[sqlx::test]
async fn general_settings_change_the_dashboard_page(pool: PgPool) {
    save(&pool, json!({ "uid": "s", "title": "Stored" })).await;
    let form = "tab=general&version=1&title=Stored&timepicker.hidden=true&liveNow=true&graphTooltip=1\
                &timepicker.refresh_intervals=30s%2C+1h&weekStart=sunday&fiscalYearStartMonth=3";
    let (status, html) = post(&pool, form).await;
    assert_eq!(status, 303, "{html}");
    let (_, _, html) = send(&pool, "superadmin", "/d/s", None).await;
    for part in ["data-crosshair", "hx-trigger=\"every 10s\"", "Every 1h"] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    assert!(
        !html.contains("Every 15m") && !html.contains("aria-label=\"Time range\""),
        "{html}"
    );
    // The box was left unticked, so editing is no longer offered.
    assert!(!html.contains("Add panel") && html.contains("Settings"), "{html}");
}
