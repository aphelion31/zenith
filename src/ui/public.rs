//! The page of a public dashboard, through the full router and without a ticket.

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{HeaderMap, Request, header},
    };
    use serde_json::{Value, json};
    use sqlx::PgPool;
    use tower::ServiceExt as _;

    use crate::{AppState, access::testing::root, sso};

    async fn visit(pool: &PgPool, path: &str, form: Option<&str>, cookie: &str) -> (u16, HeaderMap, String) {
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let mut req = Request::builder().uri(path).header(header::COOKIE, cookie);
        if form.is_some() {
            req = req
                .method("POST")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        }
        let req = req.body(Body::from(form.unwrap_or_default().to_owned())).unwrap();
        let res = crate::app(state).oneshot(req).await.unwrap();
        let (status, headers) = (res.status().as_u16(), res.headers().clone());
        let body = axum::body::to_bytes(res.into_body(), 1 << 22).await.unwrap();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    async fn publish(pool: &PgPool, settings: Value) -> Value {
        let panel = json!({ "id": 1, "type": "timeseries", "title": "Requests",
            "gridPos": { "x": 0, "y": 0, "w": 12, "h": 8 },
            "datasource": { "uid": "hidden-source" },
            "targets": [{ "refId": "A", "expr": "hidden_query_text" }],
            "links": [{ "title": "Inside", "url": "/d/other" }] });
        let board = json!({ "dashboard": { "uid": "d1", "title": "Wall board", "panels": [panel] } });
        root(pool, "POST", "/api/dashboards/db", board).await;
        root(pool, "POST", "/api/dashboards/uid/d1/public-dashboards", settings).await
    }

    #[sqlx::test]
    async fn the_page_shows_a_shared_dashboard_and_nothing_about_its_sources(pool: PgPool) {
        let link = publish(&pool, json!({ "isEnabled": true })).await;
        let path = format!("/public-dashboards/{}", link["accessToken"].as_str().unwrap());
        let (status, headers, html) = visit(&pool, &path, None, "").await;
        assert_eq!(status, 200, "{html}");
        assert!(html.contains("Wall board") && html.contains("Requests"), "{html}");
        for secret in ["hidden-source", "hidden_query_text", "/d/", "<nav", "Time range"] {
            assert!(!html.contains(secret), "{secret} in {html}");
        }
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers["x-robots-tag"], "noindex, nofollow");

        let one = format!(
            "/api/dashboards/uid/d1/public-dashboards/{}",
            link["uid"].as_str().unwrap()
        );
        root(&pool, "PATCH", &one, json!({ "timeSelectionEnabled": true })).await;
        let (_, _, html) = visit(&pool, &path, None, "").await;
        assert!(html.contains("Time range"), "{html}");

        root(&pool, "PATCH", &one, json!({ "isEnabled": false })).await;
        let (status, _, html) = visit(&pool, &path, None, "").await;
        assert!(
            status == 403 && html.contains("paused") && !html.contains("Wall board"),
            "{status} {html}"
        );
        let (status, _, html) = visit(&pool, "/public-dashboards/nothing", None, "").await;
        assert!(status == 404 && html.contains("does not exist"), "{status} {html}");
    }

    #[sqlx::test]
    async fn an_invited_visitor_gets_in_through_the_mailed_link(pool: PgPool) {
        let settings = json!({ "isEnabled": true, "share": "email", "recipients": ["a@example.com"] });
        let link = publish(&pool, settings).await;
        let token = link["accessToken"].as_str().unwrap();
        let path = format!("/public-dashboards/{token}");
        let (status, _, html) = visit(&pool, &path, None, "").await;
        assert!(
            status == 200 && html.contains("name=\"email\"") && !html.contains("Wall board"),
            "{html}"
        );
        let first = visit(&pool, &path, Some("email=a%40example.com"), "").await;
        let second = visit(&pool, &path, Some("email=b%40example.com"), "").await;
        assert_eq!((first.0, &first.2), (second.0, &second.2));
        assert_eq!(first.0, 200);

        let key = crate::session::new_token().unwrap();
        sqlx::query(
            "INSERT INTO public_dashboard_key (hash, org_id, link_uid, email, session, expires_at)
             SELECT $1, org_id, link_uid, email, false, now() + interval '1 minute' FROM public_dashboard_email",
        )
        .bind(crate::session::token_hash(&key))
        .execute(&pool)
        .await
        .unwrap();
        let mailed = format!("{path}?key={key}");
        let (status, headers, _) = visit(&pool, &mailed, None, "").await;
        assert_eq!(status, 303);
        assert_eq!(headers[header::LOCATION], path.as_str());
        let cookie = headers[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("HttpOnly") && cookie.contains(&path), "{cookie}");
        let cookie = cookie.split(';').next().unwrap();
        let (status, _, html) = visit(&pool, &path, None, cookie).await;
        assert!(status == 200 && html.contains("Wall board"), "{html}");
        let (status, _, html) = visit(&pool, &mailed, None, "").await;
        assert!(status == 404 && html.contains("was used"), "{status} {html}");
    }
}
