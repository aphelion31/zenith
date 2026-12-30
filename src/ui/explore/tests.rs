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

    let form = "source=demo&q=1%2C2%2C3&view=chart&dashboard=web&title=%3Cb%3ET&action=board";
    let (status, location, _) = send(&pool, "superadmin", "/explore", Some(form)).await;
    assert_eq!((status, location.as_str()), (303, "/d/web"));
    let saved = call(&pool, "GET", "/api/dashboards/uid/web", ADMIN, None).await.1;
    assert_eq!(saved["dashboard"]["panels"][0]["targets"][0]["stringInput"], "1,2,3");
}

/// Everything a form of the page can do with two queries and two panes, over the address alone.
#[sqlx::test]
async fn panes_hold_several_queries_and_go_where_they_are_sent(pool: PgPool) {
    for uid in ["demo", "other"] {
        let body = json!({ "name": uid, "uid": uid, "type": "testdata" });
        assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    }
    let get = async |path: &str| {
        let (status, _, html) = send(&pool, "superadmin", path, None).await;
        assert_eq!(status, 200, "{path}");
        html
    };
    let act = async |path: &str, form: &str| {
        let (status, location, html) = send(&pool, "superadmin", path, Some(form)).await;
        assert_eq!(status, 303, "{form}: {html}");
        location
    };
    // Two queries of one source, the second hidden.
    let two = "pane=0&source=demo&query0=1%2C2&query1=7%2C8&view=table&from=now-1h&to=now&action=add";
    let one = act("/explore?source=demo&q=1&view=table", two).await;
    assert!(one.contains("panes="), "{one}");
    let html = get(&one).await;
    assert!(
        html.contains("On this page") && html.contains("name=\"query1\""),
        "{html}"
    );
    assert!(
        html.contains("Refresh") && !html.contains("hx-trigger=\"every"),
        "{html}"
    );

    // Each query from its own source, asked again every minute, in a zone.
    let mixed = "pane=0&source=--+Mixed+--&ds0=demo&query0=1%2C2&ds1=other&query1=7%2C8&view=table\
                 &refresh=1m&tz=Asia%2FJakarta&fiscal=3&from=now%2FfQ&to=now&action=run";
    let both = act("/explore?source=demo&q=1&view=table", mixed).await;
    let html = get(&both).await;
    assert!(
        html.contains("name=\"ds1\"") && html.contains("hx-trigger=\"every 1m\""),
        "{html}"
    );
    assert!(html.contains("data-tz=\"Asia/Jakarta\""), "{html}");
    // The run is one entry of the history, which opens both again.
    let history = get("/explore/history").await;
    assert!(
        history.contains("1,2") && history.contains("7,8") && history.contains("Mixed"),
        "{history}"
    );

    // A second pane, its times linked, then closed.
    let split = act(&both, "pane=0&action=split").await;
    let html = get(&split).await;
    assert!(
        html.contains("id=\"right-query0\"") && html.contains("for=\"right-query0\""),
        "{html}"
    );
    assert!(
        html.contains("Link the times") && html.contains("id=\"result1\""),
        "{html}"
    );
    let linked = act(&split, "pane=1&action=link").await;
    assert!(linked.contains("linked=1") && get(&linked).await.contains("Unlink the times"));
    let alone = act(&linked, "pane=0&action=close").await;
    assert!(!alone.contains("%22right%22") && !alone.contains("linked"), "{alone}");

    // A short link, as asked and with the times of now.
    let short = act(&split, "pane=0&action=short").await;
    assert!(get(&short).await.contains("Short link:"), "{short}");
    let fixed = act(&split, "pane=0&action=short_fixed").await;
    let code = fixed.rsplit("short=").next().unwrap();
    let (status, to, _) = send(&pool, "superadmin", &format!("/goto/{code}"), None).await;
    assert!(
        status == 302 && !to.contains("now") && to.contains("%22right%22"),
        "{to}"
    );

    // One query of the two is saved, both go to a new dashboard and a new notebook.
    act(&both, "pane=0&ref=B&title=Second&action=save").await;
    let (source, query): (String, String) = sqlx::query_as("SELECT datasource_uid, query FROM saved_query")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((source.as_str(), query.as_str()), ("other", "7,8"));
    let (status, _, html) = send(&pool, "superadmin", &both, Some("pane=0&action=board")).await;
    assert!(
        status == 400 && html.contains("A new dashboard needs a title"),
        "{html}"
    );
    let board = act(&both, "pane=0&board_title=Fresh&title=P&action=board").await;
    let saved = call(
        &pool,
        "GET",
        &format!("/api/dashboards/uid/{}", &board[3..]),
        ADMIN,
        None,
    )
    .await
    .1;
    let panel = &saved["dashboard"]["panels"][0];
    assert_eq!(
        (&panel["title"], &panel["datasource"]["uid"]),
        (&json!("P"), &json!("-- Mixed --"))
    );
    assert_eq!(panel["targets"][1]["datasource"]["uid"], "other");
    assert_eq!(saved["dashboard"]["time"]["from"], "now/fQ");
    let book = act(&both, "pane=0&notebook_title=Notes&action=notebook").await;
    act(&both, &format!("pane=0&notebook={}&action=notebook", &book[11..])).await;
    let book = call(&pool, "GET", &format!("/api{book}"), ADMIN, None).await.1;
    let cells = book["cells"].as_array().unwrap();
    assert_eq!(
        (cells.len(), &cells[1]["text"], &cells[1]["source"]),
        (4, &json!("7,8"), &json!("other"))
    );
    // A viewer sends nothing to either.
    for form in [
        "pane=0&board_title=x&action=board",
        "pane=0&notebook_title=x&action=notebook",
    ] {
        assert_eq!(send(&pool, "user", &both, Some(form)).await.0, 403, "{form}");
    }

    // A panel opens here with its queries, and the page offers that.
    let html = get(&board).await;
    let link = format!("/explore/panel/{}/1?from=", &board[3..]);
    assert!(html.contains(&link), "{html}");
    let (status, to, _) = send(&pool, "superadmin", &format!("{link}now-2h&to=now"), None).await;
    assert!(status == 303 && to.contains("now-2h") && to.contains("Mixed"), "{to}");
    let gone = link.replace("/1?", "/9?");
    assert_eq!(send(&pool, "superadmin", &gone, None).await.0, 404);
}

#[sqlx::test]
async fn a_value_of_the_left_pane_leads_to_the_query_of_the_right(pool: PgPool) {
    for (uid, kind) in [("demo", "testdata"), ("logs", "loki")] {
        let body = json!({ "name": uid, "uid": uid, "type": kind, "url": "http://127.0.0.1:9" });
        assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    }
    let left = json!({ "scenarioId": "csv_content", "csvContent": "host,n\nweb,1" });
    let panes = json!({
        "a": { "datasource": "demo", "queries": [left], "view": "table" },
        "b": { "datasource": "logs", "queries": [{ "expr": "{host=\"${host}\"}" }] },
    });
    let page = format!("/explore?schemaVersion=1&panes={}", super::encode(&panes.to_string()));
    let (_, _, html) = send(&pool, "superadmin", &page, None).await;
    assert!(html.contains("<option value=\"host\">"), "{html}");
    let form = "pane=0&field=host&label=Lines+of+it&action=correlate";
    assert_eq!(send(&pool, "user", &page, Some(form)).await.0, 403);
    let (status, _, html) = send(&pool, "superadmin", &page, Some("pane=0&action=correlate")).await;
    assert!(status == 400 && html.contains("Name the field"), "{html}");
    assert_eq!(send(&pool, "superadmin", &page, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", &page, None).await;
    assert!(html.contains("Lines of it") && html.contains("source=logs"), "{html}");
    let made = call(&pool, "GET", "/api/datasources/uid/demo/correlations", ADMIN, None)
        .await
        .1;
    assert_eq!(made[0]["config"]["target"], json!({ "expr": "{host=\"${host}\"}" }));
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
    let form = "source=demo&q=1&dashboard=web&action=board";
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
    // The text of a query can be copied.
    assert!(shown("find=1").await.contains("data-copy=\"query-"));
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

/// A run of the test trace, as the address of the trace view says it.
const TRACE: &str = "panes=%7B%22left%22%3A%7B%22datasource%22%3A%22demo%22%2C%22queries%22%3A%5B%7B%22refId%22%3A%22A%22%2C%22scenarioId%22%3A%22trace%22%2C%22spanCount%22%3A5%7D%5D%2C%22view%22%3A%22trace%22%7D%7D";

async fn demo(pool: &PgPool) {
    let body = json!({ "name": "Demo", "uid": "demo", "type": "testdata" });
    assert_eq!(call(pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
}

async fn read(pool: &PgPool, path: &str) -> String {
    let (status, _, body) = send(pool, "superadmin", path, None).await;
    assert_eq!(status, 200, "{path}: {body}");
    body
}

#[sqlx::test]
async fn the_inspector_shows_statistics_requests_json_tables_and_files(pool: PgPool) {
    demo(&pool).await;
    let html = read(&pool, "/explore?source=demo&q=1%2C2%2C3&view=table").await;
    assert!(html.contains("Inspect this run"), "{html}");
    let at = "/explore/inspect?source=demo&q=1%2C2%2C3&view=table";
    let html = read(&pool, at).await;
    // statistics of the run, raw request and answer, data as JSON, errors of the run
    for part in [
        "Time of the run",
        "Raw request",
        "Raw answer",
        "Panel data",
        "The run had no errors.",
        "stringInput",
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
    // data as a table frame by frame, series joined by time, formatted values on and off
    assert!(html.contains("<table class=\"table\">") && html.contains("Show values as stored"));
    assert!(read(&pool, &format!("{at}&join=1")).await.contains("Joined by time"));
    assert!(
        read(&pool, &format!("{at}&raw=1"))
            .await
            .contains("Show formatted values")
    );
    // CSV file, also for Excel
    let plain = read(&pool, &format!("{at}&file=csv&frame=0")).await;
    let excel = read(&pool, &format!("{at}&file=csv&frame=joined&excel=1")).await;
    assert!(
        !plain.starts_with('\u{feff}') && excel.starts_with('\u{feff}'),
        "{plain} {excel}"
    );
    assert!(read(&pool, &format!("{at}&file=frames")).await.contains("\"schema\""));
    // log lines as a text file
    let logs = read(&pool, "/explore/inspect?source=demo&view=logs&q=1").await;
    assert!(logs.contains("Log lines as text"), "{logs}");
}

#[sqlx::test]
async fn a_trace_has_a_header_overview_filters_matches_graphs_and_files(pool: PgPool) {
    demo(&pool).await;
    let html = read(&pool, &format!("/explore?{TRACE}")).await;
    // header with name, start, duration, services; overview; node graph; service graph
    for part in [
        "Started ",
        "Overview of the trace",
        "Filter spans",
        "Node graph of the trace",
        "Service graph",
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
    // span filters on the page, previous and next match, a chosen part of the trace
    let html = read(&pool, &format!("/explore?{TRACE}&span_text=a&span_from0=0")).await;
    assert!(html.contains("class=\"chosen\""), "{html}");
    let html = read(&pool, &format!("/explore?{TRACE}&span_name0=zz-none&span_only0=1")).await;
    assert!(
        html.contains("No trace to draw") || !html.contains("<ol class=\"spans\">"),
        "{html}"
    );
    // trace as a file
    let at = format!("/explore/inspect?{TRACE}");
    assert!(read(&pool, &at).await.contains("Trace as Jaeger"));
    assert!(
        read(&pool, &format!("{at}&file=jaeger"))
            .await
            .contains("\"processes\"")
    );
    assert!(
        read(&pool, &format!("{at}&file=zipkin"))
            .await
            .contains("\"localEndpoint\"")
    );
    assert!(
        read(&pool, &format!("{at}&file=otlp"))
            .await
            .contains("\"resourceSpans\"")
    );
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
        status == 200 && part.contains(" fresh\"") && part.contains("every 2s"),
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
            json!({ "resultType": "streams", "stats": { "summary": { "totalBytesProcessed": 2048 } }, "result": [
                { "stream": { "app": "shop" }, "values": [["1700000200000000000", "disk full",
                    { "structuredMetadata": { "trace_id": "abc" }, "parsed": { "took": "5" } }]] } ] })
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
        // bytes read and fields grouped by type
        "2 KiB read",
        "Indexed labels",
        "Structured metadata",
        "Parsed fields",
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

#[sqlx::test]
async fn elasticsearch_counts_its_own_volume(pool: PgPool) {
    let reply = |body: String| async move {
        let answer = if body.contains("date_histogram") {
            json!({ "aggregations": { "2": { "buckets": [{ "key": 1_700_000_100_000_i64, "doc_count": 41 }] } } })
        } else {
            json!({ "hits": { "hits": [{ "_id": "1", "_index": "logs",
                "_source": { "@timestamp": "2023-11-14T22:15:00Z", "message": "disk full", "level": "error" } }] } })
        };
        axum::Json(answer)
    };
    let app = axum::Router::new().fallback(reply);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let body = json!({ "name": "E", "uid": "es", "type": "elasticsearch", "url": url,
        "jsonData": { "timeField": "@timestamp", "index": "logs" } });
    assert_eq!(call(&pool, "POST", "/api/datasources", ADMIN, Some(body)).await.0, 200);
    let logs = "/explore?source=es&view=logs&from=1700000000000&to=1700003600000&q=disk";
    let (_, _, html) = send(&pool, "superadmin", logs, None).await;
    assert!(
        html.contains("Log volume")
            && html.contains(" 41<")
            && html.contains("<mark>disk</mark> full")
            && html.contains("lv-error\">Error<"),
        "{html}"
    );
}

#[sqlx::test]
async fn the_log_view_works_in_both_panes_and_links_keep_the_pane(pool: PgPool) {
    demo(&pool).await;
    let pane = json!({ "datasource": "demo", "view": "logs",
        "queries": [{ "refId": "A", "scenarioId": "logs", "lines": 10 }] });
    let panes = super::encode(&json!({ "left": pane, "right": pane }).to_string());
    let at = format!("/explore?panes={panes}&r.live=1&l.font=large");
    let html = read(&pool, &at).await;
    // The left pane lists lines, the right one follows them; each link carries both.
    assert!(html.contains("data-tail") && html.contains("id=\"right-"), "{html}");
    assert!(html.contains("r.live=1") && html.contains("l.font=large"), "{html}");
    assert!(html.contains("/explore/tail?") && html.contains("pane=1"), "{html}");
}
