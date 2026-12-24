//! The page that holds a dashboard against a Prometheus source and names the metrics it lacks.
//! Dependencies: compat, dashboards (one, search), explore (the sources). Main functions: router.
//! Side effects: None.

use std::collections::HashMap;

use askama::Template;
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::Response,
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{
    Base, Shell,
    explore::{Source, sources},
    open, page, problem,
};
use crate::{
    AppState,
    compat::{self, Report},
    dashboards::{search, store},
    data::Key,
    error::Error,
    session::Session,
};

pub fn router() -> Router<AppState> {
    Router::new().route("/dashboards/check", get(check))
}

#[derive(Template)]
#[template(path = "compat.html")]
struct View {
    shell: Shell,
    /// (uid, title)
    boards: Vec<(String, String)>,
    board: String,
    sources: Vec<Source>,
    source: String,
    report: Option<Report>,
    error: String,
}

async fn boards(me: &Session, pool: &PgPool) -> Result<Vec<(String, String)>, Error> {
    let wanted = vec![("type".to_owned(), "dash-db".to_owned())];
    let Json(found) = search::search(me.clone(), State(pool.clone()), Query(wanted)).await?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let found = found.as_array().into_iter().flatten();
    Ok(found.map(|d| (text(&d["uid"]), text(&d["title"]))).collect())
}

async fn check(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| params.get(name).cloned().unwrap_or_default();
    let (board, source) = (field("dashboard"), field("source"));
    let found = async { Ok::<_, Error>((boards(&me, &pool).await?, sources(&me, &pool).await?)) };
    let (boards, mut sources) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    sources.retain(|s| s.kind == "prometheus");
    let mut error = String::new();
    let mut status = StatusCode::OK;
    let mut report = None;
    if !board.is_empty() && !source.is_empty() {
        let held = async {
            let Json(found) = store::one(me.clone(), State(pool.clone()), Path(board.clone())).await?;
            compat::check(&pool, Key::from_env(), &me, &found["dashboard"], &source).await
        };
        match held.await {
            Ok(found) => report = Some(found),
            Err(problem) => (status, error) = (problem.status(), problem.to_string()),
        }
    }
    let view = View {
        shell,
        boards,
        board,
        sources,
        source,
        report,
        error,
    };
    page(status, &view)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::PgPool;

    use crate::{
        tests::call,
        ui::dashboards::tests::{save, send},
    };

    #[sqlx::test]
    async fn missing_metrics_are_named(pool: PgPool) {
        let app = axum::Router::new().fallback(|| async { r#"{"status":"success","data":["up","node_load1"]}"# });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let admin = Some("superadmin");
        for (uid, kind) in [("p", "prometheus"), ("l", "loki")] {
            let source = json!({ "name": uid, "uid": uid, "type": kind, "url": url });
            assert_eq!(
                call(&pool, "POST", "/api/datasources", admin, Some(source)).await.0,
                200
            );
        }
        let row = json!({ "type": "row", "panels": [
            { "id": 2, "title": "Gone", "datasource": "${DS}", "targets": [{ "refId": "B", "expr": "rate(gone[5m]) / up" }] }] });
        let board = json!({ "uid": "b", "title": "Board", "panels": [
            { "id": 1, "title": "Load", "datasource": { "uid": "p", "type": "prometheus" },
                "targets": [{ "refId": "A", "expr": "node_load1" }] },
            { "id": 3, "title": "Lines", "datasource": { "uid": "l", "type": "loki" },
                "targets": [{ "refId": "A", "expr": "{app=\"x\"}" }] },
            row] });
        let ask =
            |uid: &str| json!({ "dashboardJson": board, "datasourceMappings": [{ "uid": uid, "type": "prometheus" }] });
        let path = "/api/dashboards/compatibility";
        let (status, report) = call(&pool, "POST", path, Some("user"), Some(ask("p"))).await;
        assert_eq!(status, 200, "{report}");
        assert_eq!(report["message"], "1 metric is missing");
        let of = &report["datasourceResults"][0];
        assert_eq!(
            (&of["totalQueries"], &of["totalMetrics"]),
            (&json!(2), &json!(3)),
            "{of}"
        );
        assert_eq!(of["missingMetrics"], json!(["gone"]));
        assert_eq!(of["queryBreakdown"][1]["compatibilityScore"], 50.0);
        assert_eq!(call(&pool, "POST", path, Some("user"), Some(ask("l"))).await.0, 404);

        save(&pool, board.clone()).await;
        let (status, _, html) = send(&pool, "user", "/dashboards/check?dashboard=b&source=p", None).await;
        assert_eq!(status, 200, "{html}");
        assert!(html.contains("2 of 3 metrics") && html.contains("gone"), "{html}");
        let (_, _, html) = send(&pool, "user", "/dashboards/check", None).await;
        assert!(html.contains("Board") && !html.contains("of 3 metrics"), "{html}");
    }
}
