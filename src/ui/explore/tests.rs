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
async fn log_lines_have_volume_controls_details_context_and_a_live_tail(pool: PgPool) {
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let base =
        "/explore?source=demo&view=logs&from=1700000000000&to=1700003600000&f.scenarioId=logs&f.labels=app%3Dshop";
    let at = async |more: &str| {
        let (status, _, html) = send(&pool, "superadmin", &format!("{base}{more}"), None).await;
        assert_eq!(status, 200);
        html
    };
    let listed = |html: &str| html.matches("<li id=\"log-").count();

    let html = at("").await;
    assert_eq!(listed(&html), 10, "{html}");
    for part in [
        "Volume of the listed lines",
        "class=\"lv-error\"",
        "10 lines received",
        "Common labels:",
        "data-copy=\"line-",
        "Link to this line",
        "Lines around this one",
        "Show in list",
        "Live tail",
        "data-more=\"end\"",
        "2023-11-14 ",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    assert!(!html.contains("style="));

    assert_eq!(listed(&at("&l.level=error").await), 1);
    assert_eq!(listed(&at("&l.find=CACHE").await), 2);
    assert!(listed(&at("&l.dedup=numbers").await) <= 10);
    assert!(!at("&l.time=off").await.contains("class=\"muted\">2023"));
    assert!(at("&l.time=ns").await.contains(".000000000"));
    assert!(at("&l.wrap=off").await.contains("logs nowrap"));
    assert!(!at("&l.font=large").await.contains(" small"));
    assert!(at("&l.details=side").await.contains(" sidebar"));
    assert!(html.contains("class=\"tok-") && !at("&l.highlight=off").await.contains("class=\"tok-"));
    let linked = at(&format!(
        "&l.line={}",
        html.split("<li id=\"log-").nth(1).unwrap().split('"').next().unwrap()
    ))
    .await;
    assert!(linked.contains("class=\"marked\""), "{linked}");
    assert!(at("&l.fields=app").await.contains(">app=shop</code>"));
    let stats = at("&l.stats=app").await;
    assert!(
        stats.contains("10 of the listed lines have it") && stats.contains("100.0%"),
        "{stats}"
    );
    let newest = |html: &str| {
        html.split("<li id=\"log-")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_owned()
    };
    let (first, turned) = (newest(&html), newest(&at("&l.order=asc").await));
    assert!(first > turned, "{first} {turned}");
    let context = at(&format!("&l.context={first}")).await;
    assert!(
        context.contains("Back to all lines") && context.contains("class=\"marked\""),
        "{context}"
    );

    let live = at("&l.live=1").await;
    assert!(
        live.contains("hx-get=\"/explore/tail?") && live.contains("data-tail-pause"),
        "{live}"
    );
    let tail = "/explore/tail?source=demo&view=logs&f.scenarioId=logs&since=0";
    let (status, _, part) = send(&pool, "superadmin", tail, None).await;
    assert!(
        status == 200 && part.contains("class=\"fresh\"") && part.contains("every 2s"),
        "{part}"
    );
    let unknown = "/explore/tail?source=gone&view=logs";
    assert_eq!(send(&pool, "superadmin", unknown, None).await.0, 404);

    let download = base.replacen("/explore?", "/explore/download?format=txt&", 1);
    let (status, _, text) = send(&pool, "superadmin", &download, None).await;
    assert!(status == 200 && text.lines().count() == 10, "{text}");
    for format in ["json", "csv"] {
        let address = download.replacen("format=txt", &format!("format={format}"), 1);
        assert_eq!(send(&pool, "superadmin", &address, None).await.0, 200);
    }
}

#[sqlx::test]
async fn loki_counts_its_own_volume_and_shows_lines_behind_a_metric_query(pool: PgPool) {
    let reply = |axum::extract::RawQuery(query): axum::extract::RawQuery| async move {
        let query = query.unwrap_or_default();
        let result = if query.contains("count_over_time") || query.contains("rate") {
            json!({ "resultType": "matrix", "result": [
                { "metric": { "level": "error" }, "values": [[1_700_000_100, "41"]] } ] })
        } else {
            json!({ "resultType": "streams", "result": [
                { "stream": { "app": "shop" }, "values": [["1700000200000000000", "disk full"]] } ] })
        };
        axum::Json(json!({ "status": "success", "data": result }))
    };
    let app = axum::Router::new().fallback(reply);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let body = json!({ "name": "L", "uid": "loki", "type": "loki", "url": url });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);

    let range = "from=1700000000000&to=1700003600000";
    let logs = format!("/explore?source=loki&view=logs&{range}&q=%7Bapp%3D%22shop%22%7D%20%7C%3D%20%22disk%22");
    let (_, _, html) = send(&pool, "superadmin", &logs, None).await;
    for part in [
        "Log volume",
        "Error 41",
        "<mark>disk</mark>",
        "Filter for",
        "Filter out",
    ] {
        assert!(html.contains(part), "missing {part} in {html}");
    }
    // A selector of metrics keeps its labels.
    let carried = format!("/explore?source=loki&view=logs&{range}&q=up%7Bapp%3D%22shop%22%7D");
    let (_, _, html) = send(&pool, "superadmin", &carried, None).await;
    assert!(
        html.contains(">{app=&#34;shop&#34;}</textarea>") || html.contains(">{app=&quot;shop&quot;}</textarea>"),
        "{html}"
    );
    let metric = format!("/explore?source=loki&view=chart&{range}&q=rate(%7Bapp%3D%22shop%22%7D%5B1m%5D)");
    let (_, _, html) = send(&pool, "superadmin", &metric, None).await;
    assert!(
        html.contains("Sample of the lines behind this") && html.contains("disk full"),
        "{html}"
    );
}
