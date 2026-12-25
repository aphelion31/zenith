//! The report pages through the full router, forms posted without script.

use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{AppState, sso, tests::call};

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

const ADMIN: Option<&str> = Some("superadmin");

#[sqlx::test]
async fn a_report_is_made_scheduled_changed_and_deleted_without_script(pool: PgPool) {
    let body = json!({ "dashboard": { "uid": "one", "title": "One" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );
    assert_eq!(send(&pool, "user", "/reports", None).await.0, 403);

    let form = "name=%3Cb%3EWeekly&dashboard=one&recipients=ops%40example.com&format=csv\
                &frequency=daily&start=2030-01-02T08%3A00&time_zone=Asia%2FJakarta";
    assert_eq!(send(&pool, "superadmin", "/reports", Some(form)).await.0, 303);
    let found = call(&pool, "GET", "/api/reports", ADMIN, None).await.1;
    assert_eq!(found[0]["schedule"]["startDate"], "2030-01-02T01:00:00Z");
    let path = format!("/reports/{}", found[0]["id"]);
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(
        html.contains("value=\"2030-01-02T08:00\"") && !html.contains("<b>"),
        "{html}"
    );

    let (status, _, html) = send(&pool, "superadmin", "/reports", Some("name=Empty")).await;
    assert!(status == 400 && html.contains("value=\"Empty\""));
    let form = "name=Renamed&dashboard=one&paused=on";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let (_, _, html) = send(&pool, "superadmin", "/reports", None).await;
    assert!(html.contains("Renamed") && html.contains("Paused"));
    // No mail server is set up here, so sending is refused and said so.
    let (status, _, html) = send(&pool, "superadmin", &path, Some("action=send")).await;
    assert!(status >= 400 && html.contains("role=\"alert\""));
    let form = "action=delete&confirm=on";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
}

#[sqlx::test]
async fn editing_keeps_what_the_form_does_not_show(pool: PgPool) {
    let body = json!({ "dashboard": { "uid": "one", "title": "One" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );
    let range = json!({ "from": "now-1h", "to": "now" });
    let body = json!({ "name": "Weekly", "formats": ["image"],
        "dashboards": [{ "dashboard": { "uid": "one" }, "timeRange": range }] });
    let made = call(&pool, "POST", "/api/reports", ADMIN, Some(body)).await.1;
    let api = format!("/api/reports/{}", made["id"]);
    let path = format!("/reports/{}", made["id"]);

    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(
        html.contains("value=\"image\" checked") && !html.contains("value=\"pdf\" checked"),
        "{html}"
    );
    let form = "name=Renamed&dashboard=one";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let found = call(&pool, "GET", &api, ADMIN, None).await.1;
    assert_eq!(found["dashboards"][0]["timeRange"], range);

    let form = "name=Renamed&dashboard=one&vars-one=var-env%3Dprod%26env%3Da%2526b";
    assert_eq!(send(&pool, "superadmin", &path, Some(form)).await.0, 303);
    let found = call(&pool, "GET", &api, ADMIN, None).await.1;
    assert_eq!(
        found["dashboards"][0]["reportVariables"],
        json!({ "env": ["prod", "a&b"] })
    );
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(
        html.contains("value=\"env=prod&") && html.contains("env=a%26b\""),
        "{html}"
    );

    // A refused edit shows what was typed, not what is stored.
    let (status, _, html) = send(&pool, "superadmin", &path, Some("name=Typed&start=2030-01-02T08%3A00")).await;
    assert!(status == 400 && html.contains("value=\"Typed\""), "{html}");
    let form = "name=Typed&dashboard=one&time_zone=Mars";
    let (status, _, html) = send(&pool, "superadmin", &path, Some(form)).await;
    assert!(status == 400 && html.contains("value=\"Mars\""), "{html}");

    // An unreadable range is refused at once, not when the report is due.
    let form = "name=Typed&dashboard=one&from=yesterday";
    let (status, _, html) = send(&pool, "superadmin", &path, Some(form)).await;
    assert!(
        status == 400 && html.contains("value=\"yesterday\"") && html.contains("such as now-24h"),
        "{html}"
    );

    // A stored dashboard that is gone stays ticked, so saving cannot drop it unseen.
    assert_eq!(
        call(&pool, "DELETE", "/api/dashboards/uid/one", ADMIN, None).await.0,
        200
    );
    let (_, _, html) = send(&pool, "superadmin", &path, None).await;
    assert!(html.contains("value=\"one\" checked"), "{html}");
}

/// POST of a `multipart/form-data` form, as a browser sends the settings.
async fn upload(pool: &PgPool, parts: &[(&str, &[u8])]) -> (u16, String) {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let mut claims = sso::tests::claims("superadmin", now + 60);
    claims["email"] = json!("superadmin@example.com");
    let mut body = Vec::new();
    for (name, data) in parts {
        let file = if name.ends_with("Url") {
            "; filename=\"logo.png\""
        } else {
            ""
        };
        body.extend(format!("--x\r\nContent-Disposition: form-data; name=\"{name}\"{file}\r\n\r\n").into_bytes());
        body.extend_from_slice(data);
        body.extend(b"\r\n");
    }
    body.extend(b"--x--\r\n");
    let request = Request::post("/reports/settings")
        .header(sso::HEADER, sso::tests::sign(sso::tests::SECRET, &claims))
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=x")
        .body(Body::from(body))
        .unwrap();
    let state = AppState {
        pool: pool.clone(),
        secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
    };
    let res = crate::app(state).oneshot(request).await.unwrap();
    let status = res.status().as_u16();
    let body = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[sqlx::test]
async fn options_tables_and_branding_are_set_without_script(pool: PgPool) {
    let panel = |id: u64| json!({ "id": id, "title": format!("Panel {id}"), "targets": [{ "refId": "A" }] });
    let body = json!({ "dashboard": { "uid": "one", "title": "One", "panels": [panel(1), panel(2)] } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(body)).await.0,
        200
    );
    // A dashboard page offers a report of what it shows, and the form arrives filled in.
    let (_, _, html) = send(&pool, "superadmin", "/d/one?from=now-2d&var-env=prod", None).await;
    assert!(
        html.contains("/reports?dashboard=one&#38;from=now-2d&#38;to=now&#38;var-env=prod"),
        "{html}"
    );
    let prefilled = "/reports?dashboard=one&from=now-2d&to=now&var-env=prod";
    let (_, _, html) = send(&pool, "superadmin", prefilled, None).await;
    for part in [
        "value=\"One\"",
        "value=\"now-2d\"",
        "value=\"env=prod\"",
        "name=\"table-one\" value=\"2\" checked",
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }

    let form = "name=R&dashboard=one&tables-one=1%2C2&table-one=2&layout=simple&csvEncoding=utf-16le&variables=on";
    assert_eq!(send(&pool, "superadmin", "/reports", Some(form)).await.0, 303);
    let found = call(&pool, "GET", "/api/reports", ADMIN, None).await.1;
    assert_eq!(found[0]["dashboards"][0]["tables"], json!([2]));
    let options = &found[0]["options"];
    assert_eq!(
        (
            &options["layout"],
            &options["csvEncoding"],
            &options["pdfCombineOneFile"]
        ),
        (&json!("simple"), &json!("utf-16le"), &json!(false))
    );
    assert_eq!(options["pdfShowTemplateVariables"], true);

    let png = resvg::tiny_skia::Pixmap::new(8, 8).unwrap().encode_png().unwrap();
    let parts: [(&str, &[u8]); 6] = [
        ("header", b"on"),
        ("kind-0", b"text"),
        ("value-0", b"<i>Ops"),
        ("mode", b"none"),
        ("reportLogoUrl", &png),
        ("emailLogoUrl", b""),
    ];
    assert_eq!(upload(&pool, &parts).await.0, 303);
    let found = call(&pool, "GET", "/api/reports/settings", ADMIN, None).await.1;
    assert_eq!(found["footerItems"][0]["value"], "<i>Ops");
    assert_eq!(found["branding"]["reportLogoUrl"], "/api/reports/images/report-logo");
    assert_eq!(found["branding"]["emailLogoUrl"], "");
    let (_, _, html) = send(&pool, "superadmin", "/reports", None).await;
    assert!(html.contains("/api/reports/images/report-logo") && !html.contains("<i>Ops"));
    // Saving again without a file keeps the logo, what is no PNG is refused.
    assert_eq!(upload(&pool, &[("titled", b"on")]).await.0, 303);
    let found = call(&pool, "GET", "/api/reports/settings", ADMIN, None).await.1;
    assert_eq!(found["branding"]["reportLogoUrl"], "/api/reports/images/report-logo");
    assert_eq!(upload(&pool, &[("reportLogoUrl", b"<svg")]).await.0, 400);
}

#[sqlx::test]
async fn the_settings_form_offers_six_rows_and_keeps_what_was_typed(pool: PgPool) {
    let (_, _, html) = send(&pool, "superadmin", "/reports", None).await;
    assert!(html.contains("name=\"kind-5\""), "{html}");
    let parts: [(&str, &[u8]); 4] = [
        ("kind-0", b"text"),
        ("value-0", b"Typed footer"),
        ("mode", b"sent-by"),
        ("link", b"ftp://example.com"),
    ];
    let (status, html) = upload(&pool, &parts).await;
    assert_eq!(status, 400);
    for part in [
        "value=\"Typed footer\"",
        "value=\"ftp://example.com\"",
        "role=\"alert\"",
    ] {
        assert!(html.contains(part), "{part}: {html}");
    }
}
