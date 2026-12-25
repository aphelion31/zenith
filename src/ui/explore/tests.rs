//! Explore through the full router with the built-in test data source.

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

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

#[sqlx::test]
async fn a_query_runs_is_remembered_starred_and_added_to_a_dashboard(pool: PgPool) {
    let (status, _, html) = send(&pool, "superadmin", "/explore", None).await;
    assert!(status == 200 && html.contains("No source to ask yet"));
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let body = json!({ "dashboard": { "uid": "web", "title": "Web" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );

    let form = "source=demo&q=1%2C2%2C3&view=table&from=now-1h&to=now&action=run";
    let (status, location, _) = send(&pool, "superadmin", "/explore", Some(form)).await;
    assert_eq!(status, 303);
    let (_, _, html) = send(&pool, "superadmin", &location, None).await;
    assert!(html.contains("<table") && html.contains("1,2,3") && html.contains("Add to a dashboard"));

    let history = |html: &str| {
        let value = html.split("name=\"uid\" value=\"").nth(1).unwrap();
        value.split('"').next().unwrap().to_owned()
    };
    let form = format!("uid={}&action=star", history(&html));
    assert_eq!(send(&pool, "superadmin", "/explore", Some(&form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/explore?starred=1", None).await;
    assert!(html.contains("Starred<span"));

    let form = "source=demo&q=1%2C2%2C3&view=chart&dashboard=web&title=%3Cb%3ET&action=add";
    let (status, location, _) = send(&pool, "superadmin", "/explore", Some(form)).await;
    assert_eq!((status, location.as_str()), (303, "/d/web"));
    let saved = call(&pool, "GET", "/api/dashboards/uid/web", ADMIN, None).await.1;
    assert_eq!(saved["dashboard"]["panels"][0]["targets"][0]["stringInput"], "1,2,3");
}

#[sqlx::test]
async fn a_viewer_may_look_but_not_add_to_a_dashboard(pool: PgPool) {
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let body = json!({ "dashboard": { "uid": "web", "title": "Web" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );
    let (_, _, html) = send(&pool, "user", "/explore?source=demo&q=%3Ci%3E", None).await;
    assert!(!html.contains("Add to a dashboard") && !html.contains("<i>"));
    let form = "source=demo&q=1&dashboard=web&action=add";
    assert_eq!(send(&pool, "user", "/explore", Some(form)).await.0, 403);
    let saved: Value = call(&pool, "GET", "/api/dashboards/uid/web", ADMIN, None).await.1;
    assert!(saved["dashboard"]["panels"].as_array().is_none_or(Vec::is_empty));
}

#[sqlx::test]
async fn metric_names_of_a_source_link_into_explore(pool: PgPool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let names = axum::Router::new().fallback(|| async { r#"{"status":"success","data":["up","<b>x","go_info"]}"# });
    tokio::spawn(async move { axum::serve(listener, names).await });
    let body = json!({ "name": "P", "uid": "p", "type": "prometheus", "url": url });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);

    let (status, _, html) = send(&pool, "user", "/explore/metrics", None).await;
    assert!(
        status == 200 && html.contains("go_info") && !html.contains("<b>x"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "user", "/explore/metrics?source=p&filter=UP", None).await;
    assert!(html.contains("q=up") && !html.contains("q=go_info"), "{html}");
    let (_, _, html) = send(&pool, "user", "/explore/metrics?source=p&prefix=go", None).await;
    assert!(html.contains("q=go_info") && !html.contains("q=up"), "{html}");
    assert!(html.contains("Prefixes") && html.contains("prefix=up"), "{html}");
}

#[sqlx::test]
async fn only_a_superadmin_gets_the_support_bundle(pool: PgPool) {
    let path = "/admin/server/support-bundle";
    assert_eq!(send(&pool, "user", path, None).await.0, 403);
    let (status, _, body) = send(&pool, "superadmin", path, None).await;
    assert!(status == 200 && body.contains("\"statistics\""), "{body}");
}

#[sqlx::test]
async fn queries_are_saved_for_oneself_or_shared_with_the_org(pool: PgPool) {
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let page = "/explore/saved";
    let save = |title: &str, more: &str| format!("source=demo&q=1%2C2&view=table&action=save&title={title}{more}");
    let ours = save("Ours", "&description=For+the+night+shift&shared=1");
    let (status, location, html) = send(&pool, "superadmin", "/explore", Some(&ours)).await;
    assert!(status == 303 && location.ends_with(page), "{html}");
    // A viewer keeps queries, but does not decide what the org sees.
    assert_eq!(send(&pool, "user", "/explore", Some(&ours)).await.0, 403);
    assert_eq!(send(&pool, "user", "/explore", Some(&save("Mine", ""))).await.0, 303);
    assert_eq!(send(&pool, "user", "/explore", Some(&save("", ""))).await.0, 400);

    let (_, _, html) = send(&pool, "superadmin", page, None).await;
    assert!(html.contains("shared by you") && !html.contains("Mine"), "{html}");
    let (_, _, html) = send(&pool, "user", page, None).await;
    assert!(html.contains("Ours") && html.contains("For the night shift"), "{html}");
    assert!(
        html.contains("q=1%2C2&#38;view=table") || html.contains("q=1%2C2&amp;view=table"),
        "{html}"
    );
    let (_, _, html) = send(&pool, "user", "/explore/saved?find=NIGHT&source=demo", None).await;
    assert!(html.contains("Ours") && !html.contains(">Mine<"), "{html}");

    let uid = async |title: &str| -> String {
        sqlx::query_scalar("SELECT uid FROM saved_query WHERE title = $1")
            .bind(title)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let (ours, mine) = (uid("Ours").await, uid("Mine").await);
    let delete = format!("uid={ours}&action=delete");
    assert_eq!(send(&pool, "user", page, Some(&delete)).await.0, 404);
    let rename = format!("uid={mine}&action=update&title=Night");
    assert_eq!(send(&pool, "superadmin", page, Some(&rename)).await.0, 404);
    assert_eq!(send(&pool, "user", page, Some(&rename)).await.0, 303);
    assert_eq!(uid("Night").await, mine);
    assert_eq!(send(&pool, "superadmin", page, Some(&delete)).await.0, 303);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM saved_query")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 1);
}

#[sqlx::test]
async fn a_saved_query_keeps_every_box(pool: PgPool) {
    let body = json!({ "name": "J", "uid": "j", "type": "jaeger", "url": "http://127.0.0.1:1" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let form = "source=j&q=&view=table&action=save&title=Slow&f.queryType=search&f.service=api";
    let (status, _, html) = send(&pool, "superadmin", "/explore", Some(form)).await;
    assert_eq!(status, 303, "{html}");
    let (_, _, html) = send(&pool, "superadmin", "/explore/saved", None).await;
    assert!(
        html.contains("f%2EqueryType") || html.contains("f.queryType=search"),
        "{html}"
    );
    assert!(html.contains("service=api"), "{html}");
}

#[sqlx::test]
async fn a_streamed_tempo_search_asks_for_one_slice_after_another(pool: PgPool) {
    let body = json!({ "name": "T", "uid": "t", "type": "tempo", "url": "http://127.0.0.1:1",
                       "jsonData": { "streamingEnabled": { "search": true } } });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let (status, _, html) = send(&pool, "superadmin", "/explore?source=t&q=%7B%7D&view=table", None).await;
    assert_eq!(status, 200);
    assert!(html.contains("/explore/stream?source=t"), "{html}");
    // Nothing listens there, so the first slice ends the search with its error.
    let part = "/explore/stream?source=t&q=%7B%7D&from=0&to=100000&part=0&left=20";
    let (status, _, html) = send(&pool, "superadmin", part, None).await;
    assert_eq!(status, 200, "{html}");
    assert!(!html.contains("hx-get"), "{html}");
}

#[sqlx::test]
async fn log_lines_download_until_the_setting_hides_them(pool: PgPool) {
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let asked = "source=demo&view=logs&from=now-1h&to=now&f.scenarioId=logs";
    let (_, _, html) = send(&pool, "superadmin", &format!("/explore?{asked}"), None).await;
    assert!(html.contains("/explore/download?format=csv"), "{html}");
    let file = async |format: &str| {
        send(
            &pool,
            "superadmin",
            &format!("/explore/download?format={format}&{asked}"),
            None,
        )
        .await
    };
    let (status, _, text) = file("txt").await;
    assert_eq!((status, text.lines().count()), (200, 10), "{text}");
    assert!(text.contains("\tlevel="), "{text}");
    let (_, _, text) = file("json").await;
    let list: Value = serde_json::from_str(&text).unwrap();
    assert!(list[0]["time"].is_string() && list[0]["line"].is_string(), "{text}");
    let (_, _, text) = file("csv").await;
    assert!(
        text.starts_with("time,labels,line\n") && text.lines().count() == 11,
        "{text}"
    );
    assert_eq!(file("exe").await.0, 404);
    assert_eq!(super::cell("=1+1"), "'=1+1");

    sqlx::query("INSERT INTO server_setting VALUES ('explore.hide_logs_download', 'true')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(file("txt").await.0, 403);
    let (_, _, html) = send(&pool, "superadmin", &format!("/explore?{asked}"), None).await;
    assert!(!html.contains("/explore/download"), "{html}");
}

#[sqlx::test]
async fn the_history_page_finds_comments_shares_saves_and_forgets(pool: PgPool) {
    for uid in ["demo", "other"] {
        let body = json!({ "name": uid, "uid": uid, "type": "testdata" });
        assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    }
    for (source, query) in [("demo", "1,2,3"), ("other", "7,8,9")] {
        let query = query.replace(',', "%2C");
        let form = format!("source={source}&q={query}&view=table&action=run");
        assert_eq!(send(&pool, "superadmin", "/explore", Some(&form)).await.0, 303);
    }
    const PAGE: &str = "/explore/history";
    let shown = async |query: &str| send(&pool, "superadmin", &format!("{PAGE}?{query}"), None).await.2;
    let act = async |form: String| {
        let (status, location, html) = send(&pool, "superadmin", &format!("{PAGE}?find=1"), Some(&form)).await;
        assert_eq!(status, 303, "{form}: {html}");
        location
    };
    let uid: String = sqlx::query_scalar("SELECT uid FROM query_history WHERE datasource_uid = 'demo'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let both = |html: &str| (html.contains("1,2,3"), html.contains("7,8,9"));

    // Text, sources, days and order narrow or turn the list.
    let all = shown("").await;
    assert!(both(&all) == (true, true) && all.find("7,8,9") < all.find("1,2,3"));
    let old = shown("sort=oldest").await;
    assert!(old.find("1,2,3") < old.find("7,8,9"));
    assert_eq!(both(&shown("find=2%2C3").await), (true, false));
    assert_eq!(both(&shown("source=other").await), (false, true));
    assert_eq!(both(&shown("source=other&source=demo").await), (true, true));
    assert_eq!(both(&shown("to=2020-01-01").await), (false, false));
    assert_eq!(both(&shown("from=2020-01-01").await), (true, true));

    // Whatever is done, the filters stay in the address.
    let next = act(format!("uid={uid}&action=comment&comment=slow+%3Ci%3E")).await;
    assert!(next.ends_with("/explore/history?find=1"), "{next}");
    let html = shown("find=slow").await;
    assert!(
        both(&html) == (true, false) && html.contains("slow &#60;i&#62;"),
        "{html}"
    );
    act(format!("uid={uid}&action=star")).await;
    assert_eq!(both(&shown("starred=1").await), (true, false));
    act("action=tab&starred_first=1".to_owned()).await;
    assert_eq!(both(&shown("").await), (true, false));
    assert_eq!(both(&shown("starred=0").await), (true, true));

    // The short link opens the same query again.
    let next = act(format!("uid={uid}&action=share")).await;
    let query = next.split_once('?').unwrap().1.to_owned();
    let html = shown(&query).await;
    let link = html
        .split("/goto/")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_owned();
    let (status, to, _) = send(&pool, "superadmin", &format!("/goto/{link}"), None).await;
    assert!(
        status == 302 && to.starts_with("../explore?source=demo&q=1%2C2%2C3"),
        "{to}"
    );

    act(format!("uid={uid}&action=save&title=Mine")).await;
    let saved = send(&pool, "superadmin", "/explore/saved", None).await.2;
    assert!(saved.contains("Mine") && saved.contains("1,2,3"));

    // Nobody else changes the entry, and an unknown request changes nothing.
    let theirs = format!("uid={uid}&action=forget");
    assert_eq!(send(&pool, "user", PAGE, Some(&theirs)).await.0, 404);
    assert_eq!(send(&pool, "superadmin", PAGE, Some("action=x")).await.0, 400);
    act("action=tab".to_owned()).await;
    act(theirs).await;
    assert_eq!(both(&shown("").await), (false, true));
}

#[sqlx::test]
async fn unstarred_queries_go_after_two_weeks(pool: PgPool) {
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    for query in ["1", "2", "3"] {
        let form = format!("source=demo&q={query}&action=run");
        assert_eq!(send(&pool, "superadmin", "/explore", Some(&form)).await.0, 303);
    }
    // One old, one old with a star, one of thirteen days.
    sqlx::query(
        "UPDATE query_history SET starred = queries::text LIKE '%\"2\"%',
             created_at = now() - CASE WHEN queries::text LIKE '%\"3\"%' THEN interval '13 days' ELSE interval '15 days' END",
    )
    .execute(&pool)
    .await
    .unwrap();
    crate::history::expire(&pool).await.unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT queries->0->>'stringInput' FROM query_history ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, ["2", "3"]);
}
