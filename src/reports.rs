//! Reports: stored definitions and their rendering as CSV or PDF. A report sends data out of the
//! server, so only org Admins work with them.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, SecondsFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    AppState,
    data::query::{Range, instant, run_queries},
    error::Error,
    session::Session,
    ui::{board_panels, default_source, panel_queries},
};

const MAX_DASHBOARDS: usize = 10;
const PAGE_LINES: usize = 60;
const LINE_CHARS: usize = 120;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/reports", get(list).post(create))
        .route("/api/reports/settings", get(settings).post(set_settings))
        .route("/api/reports/dashboards/{uid}", get(by_dashboard))
        .route("/api/reports/render/csvs", get(csvs))
        .route("/api/reports/render/pdfs", get(pdfs))
        .route("/api/reports/{id}", get(read).put(update).delete(remove))
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Report not found")
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Spec {
    name: String,
    recipients: String,
    reply_to: String,
    subject: String,
    message: String,
    formats: Vec<String>,
    dashboards: Vec<Item>,
    schedule: Value,
    options: Value,
    state: String,
    enable_dashboard_url: bool,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Item {
    dashboard: Board,
    time_range: Value,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Board {
    uid: String,
    name: String,
}

async fn check(pool: &PgPool, org_id: i64, spec: &Spec) -> Result<(), Error> {
    if spec.name.trim().is_empty() || spec.name.len() > 200 {
        return Err(bad("A report needs a name of at most 200 characters"));
    }
    if spec.formats.iter().any(|f| !matches!(f.as_str(), "pdf" | "csv")) {
        return Err(bad("Formats are pdf and csv"));
    }
    if spec.dashboards.is_empty() || spec.dashboards.len() > MAX_DASHBOARDS {
        return Err(bad("A report holds 1 to 10 dashboards"));
    }
    for item in &spec.dashboards {
        load(pool, org_id, &item.dashboard.uid).await?;
    }
    Ok(())
}

async fn load(pool: &PgPool, org_id: i64, uid: &str) -> Result<Value, Error> {
    sqlx::query_scalar("SELECT data FROM dashboard WHERE org_id = $1 AND uid = $2")
        .bind(org_id)
        .bind(uid)
        .fetch_optional(pool)
        .await?
        .ok_or(Error::new(StatusCode::NOT_FOUND, "Dashboard not found"))
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    org_id: i64,
    user_id: i64,
    spec: Value,
    created: String,
    updated: String,
}

impl Row {
    fn view(self) -> Value {
        let mut view = self.spec;
        view["id"] = json!(self.id);
        view["orgId"] = json!(self.org_id);
        view["userId"] = json!(self.user_id);
        view["created"] = json!(self.created);
        view["updated"] = json!(self.updated);
        view
    }
}

/// Every report of the org, or the one with `id`.
async fn rows(pool: &PgPool, org_id: i64, id: Option<i64>) -> Result<Vec<Value>, Error> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, org_id, user_id, spec, to_json(created_at) #>> '{}' AS created,
             to_json(updated_at) #>> '{}' AS updated
         FROM report WHERE org_id = $1 AND ($2::bigint IS NULL OR id = $2) ORDER BY id",
    )
    .bind(org_id)
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Row::view).collect())
}

async fn list(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    Ok(Json(rows(&pool, me.org_id, None).await?.into()))
}

async fn read(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let found = rows(&pool, me.org_id, Some(id)).await?.pop();
    Ok(Json(found.ok_or_else(missing)?))
}

async fn by_dashboard(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    load(&pool, me.org_id, &uid).await?;
    let mut all = rows(&pool, me.org_id, None).await?;
    all.retain(|report| {
        let mut items = report["dashboards"].as_array().into_iter().flatten();
        items.any(|item| item["dashboard"]["uid"] == uid.as_str())
    });
    Ok(Json(all.into()))
}

async fn create(me: Session, State(pool): State<PgPool>, Json(spec): Json<Spec>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&pool, me.org_id, &spec).await?;
    let id: i64 = sqlx::query_scalar("INSERT INTO report (org_id, user_id, spec) VALUES ($1, $2, $3) RETURNING id")
        .bind(me.org_id)
        .bind(me.account_id)
        .bind(sqlx::types::Json(&spec))
        .fetch_one(&pool)
        .await?;
    Ok(Json(json!({ "id": id, "message": "Report created" })))
}

async fn update(
    me: Session,
    State(pool): State<PgPool>,
    Path(id): Path<i64>,
    Json(spec): Json<Spec>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    check(&pool, me.org_id, &spec).await?;
    // The one who saves it becomes the one whose permissions it runs with.
    let done =
        sqlx::query("UPDATE report SET user_id = $3, spec = $4, updated_at = now() WHERE org_id = $1 AND id = $2")
            .bind(me.org_id)
            .bind(id)
            .bind(me.account_id)
            .bind(sqlx::types::Json(&spec))
            .execute(&pool)
            .await?;
    if done.rows_affected() == 0 {
        return Err(missing());
    }
    Ok(Json(json!({ "message": "Report updated" })))
}

async fn remove(me: Session, State(pool): State<PgPool>, Path(id): Path<i64>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let done = sqlx::query("DELETE FROM report WHERE org_id = $1 AND id = $2")
        .bind(me.org_id)
        .bind(id)
        .execute(&pool)
        .await?;
    if done.rows_affected() == 0 {
        return Err(missing());
    }
    Ok(Json(json!({ "message": "Report deleted" })))
}

async fn settings(me: Session, State(pool): State<PgPool>) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    let found: Option<Value> = sqlx::query_scalar("SELECT settings FROM report_setting WHERE org_id = $1")
        .bind(me.org_id)
        .fetch_optional(&pool)
        .await?;
    let mut settings =
        found.unwrap_or_else(|| json!({ "pdfDashboardTitleEnabled": true, "pdfTimeRangeEnabled": true }));
    settings["orgId"] = json!(me.org_id);
    Ok(Json(settings))
}

/// Only what the rendering uses is kept.
#[derive(Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    pdf_dashboard_title_enabled: bool,
    pdf_time_range_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            pdf_dashboard_title_enabled: true,
            pdf_time_range_enabled: true,
        }
    }
}

async fn set_settings(
    me: Session,
    State(pool): State<PgPool>,
    Json(new): Json<Settings>,
) -> Result<Json<Value>, Error> {
    me.require_org_admin()?;
    sqlx::query(
        "INSERT INTO report_setting (org_id, settings) VALUES ($1, $2)
         ON CONFLICT (org_id) DO UPDATE SET settings = excluded.settings",
    )
    .bind(me.org_id)
    .bind(sqlx::types::Json(&new))
    .execute(&pool)
    .await?;
    Ok(Json(json!({ "message": "Report settings saved" })))
}

/// One panel's result as rows of text.
struct Table {
    title: String,
    head: Vec<String>,
    rows: Vec<Vec<String>>,
}

/// Runs the panels of one dashboard with the permissions of `account`, an Admin of the org.
async fn tables(pool: &PgPool, org_id: i64, item: &Item, settings: &Settings) -> Result<Vec<Table>, Error> {
    let board = load(pool, org_id, &item.dashboard.uid).await?;
    let now = chrono::Utc::now().timestamp_millis();
    let pick = |key: &str, default: i64| {
        let asked = &item.time_range[key];
        let value = if asked.is_null() || asked == "" {
            &board["time"][key]
        } else {
            asked
        };
        instant(value, now, default).ok_or(bad("Time range is not valid"))
    };
    let range = Range {
        from: pick("from", now - 6 * 3_600_000)?,
        to: pick("to", now)?,
    };
    let default = default_source(pool, org_id).await?;
    let mut found = Vec::new();
    for panel in board_panels(&board) {
        let (queries, hidden) = panel_queries(panel, default.as_deref(), range);
        if queries.is_empty() {
            continue;
        }
        let mut title = panel["title"].as_str().unwrap_or_default().to_owned();
        if settings.pdf_dashboard_title_enabled {
            title = format!("{} / {title}", board["title"].as_str().unwrap_or_default());
        }
        if settings.pdf_time_range_enabled {
            title = format!("{title} ({} to {})", time(range.from), time(range.to));
        }
        let results = match run_queries(pool, org_id, queries, range).await {
            Ok(results) => results,
            Err(_) => {
                found.push(failed(title, "This panel cannot be queried"));
                continue;
            }
        };
        for (ref_id, outcome) in results {
            if hidden.contains(&ref_id) {
                continue;
            }
            match outcome {
                Ok(frames) => {
                    for frame in frames {
                        found.push(table(title.clone(), &frame.to_json(&ref_id)));
                    }
                }
                Err(error) => found.push(failed(title.clone(), &error)),
            }
        }
    }
    Ok(found)
}

fn failed(title: String, error: &str) -> Table {
    Table {
        title,
        head: vec!["error".into()],
        rows: vec![vec![error.into()]],
    }
}

fn time(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms).map_or_else(String::new, |t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// Turns the query API form of a frame, columns, into rows.
fn table(title: String, frame: &Value) -> Table {
    let fields = frame["schema"]["fields"].as_array().cloned().unwrap_or_default();
    let columns = &frame["data"]["values"];
    let length = columns[0].as_array().map_or(0, Vec::len);
    let head = fields
        .iter()
        .map(|f| f["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    let rows = (0..length)
        .map(|row| {
            fields
                .iter()
                .enumerate()
                .map(|(i, field)| match &columns[i][row] {
                    Value::Null => String::new(),
                    Value::String(text) => text.clone(),
                    Value::Number(n) if field["type"] == "time" => time(n.as_i64().unwrap_or_default()),
                    other => other.to_string(),
                })
                .collect()
        })
        .collect();
    Table { title, head, rows }
}

fn csv_cell(text: &str) -> String {
    // A spreadsheet would run a cell starting like this as a formula.
    let formula =
        text.starts_with(['=', '+', '@', '\t', '\r']) || (text.starts_with('-') && text.parse::<f64>().is_err());
    let text = if formula { format!("'{text}") } else { text.to_owned() };
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text
    }
}

fn csv(tables: &[Table]) -> String {
    let line = |cells: &[String]| cells.iter().map(|c| csv_cell(c)).collect::<Vec<_>>().join(",") + "\r\n";
    tables
        .iter()
        .map(|table| {
            let rows: String = table.rows.iter().map(|row| line(row)).collect();
            line(std::slice::from_ref(&table.title)) + &line(&table.head) + &rows
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// A text-only PDF in a built-in fixed width font. Characters outside ASCII show as `?`.
fn pdf(title: &str, tables: &[Table], landscape: bool) -> Vec<u8> {
    let mut lines = vec![title.to_owned()];
    for table in tables {
        lines.extend([String::new(), table.title.clone(), table.head.join(" | ")]);
        lines.extend(table.rows.iter().map(|row| row.join(" | ")));
    }
    let (width, height) = if landscape { (842, 595) } else { (595, 842) };
    let per_page = if landscape { PAGE_LINES * 2 / 3 } else { PAGE_LINES };
    let wide = if landscape { LINE_CHARS * 3 / 2 } else { LINE_CHARS };
    let escape = |line: &str| {
        let mut text = String::new();
        for c in line.chars().take(wide) {
            match c {
                '(' | ')' | '\\' => text.extend(['\\', c]),
                ' '..='~' => text.push(c),
                _ => text.push('?'),
            }
        }
        text
    };
    let pages: Vec<&[String]> = lines.chunks(per_page).collect();
    // Objects: 1 catalog, 2 page list, 3 font, then a page and its content for each page.
    let kids: Vec<String> = (0..pages.len()).map(|i| format!("{} 0 R", 4 + i * 2)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), pages.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".to_owned(),
    ];
    for (i, page) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] \
             /Resources << /Font << /F 3 0 R >> >> /Contents {} 0 R >>",
            5 + i * 2
        ));
        let text: String = page.iter().map(|line| format!("({}) '\n", escape(line))).collect();
        let stream = format!("BT /F 7 Tf 11 TL 36 {} Td\n{text}ET", height - 30);
        objects.push(format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()));
    }
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let start = out.len();
    out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    out.extend(offsets.iter().map(|offset| format!("{offset:010} 00000 n \n")));
    out += &format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n",
        objects.len() + 1
    );
    out.into_bytes()
}

#[derive(Deserialize)]
struct Render {
    /// Dashboard uids separated by commas.
    dashboards: String,
    title: Option<String>,
    orientation: Option<String>,
}

async fn render(pool: &PgPool, me: &Session, asked: &Render) -> Result<Vec<Table>, Error> {
    me.require_org_admin()?;
    let uids: Vec<&str> = asked.dashboards.split(',').filter(|uid| !uid.is_empty()).collect();
    if uids.is_empty() || uids.len() > MAX_DASHBOARDS {
        return Err(bad("Name 1 to 10 dashboards"));
    }
    let found: Option<Settings> =
        sqlx::query_scalar::<_, sqlx::types::Json<Settings>>("SELECT settings FROM report_setting WHERE org_id = $1")
            .bind(me.org_id)
            .fetch_optional(pool)
            .await?
            .map(|found| found.0);
    let settings = found.unwrap_or_default();
    let mut all = Vec::new();
    for uid in uids {
        let item = Item {
            dashboard: Board {
                uid: uid.to_owned(),
                name: String::new(),
            },
            time_range: Value::Null,
        };
        all.extend(tables(pool, me.org_id, &item, &settings).await?);
    }
    Ok(all)
}

fn download(kind: &'static str, name: &'static str, body: Vec<u8>) -> Response {
    let disposition = format!("attachment; filename=\"{name}\"");
    (
        [
            (header::CONTENT_TYPE, kind.to_owned()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        body,
    )
        .into_response()
}

async fn csvs(me: Session, State(pool): State<PgPool>, Query(asked): Query<Render>) -> Result<Response, Error> {
    let tables = render(&pool, &me, &asked).await?;
    Ok(download(
        "text/csv; charset=utf-8",
        "report.csv",
        csv(&tables).into_bytes(),
    ))
}

async fn pdfs(me: Session, State(pool): State<PgPool>, Query(asked): Query<Render>) -> Result<Response, Error> {
    let tables = render(&pool, &me, &asked).await?;
    let title = asked.title.as_deref().unwrap_or("Report");
    let landscape = asked.orientation.as_deref() == Some("landscape");
    Ok(download(
        "application/pdf",
        "report.pdf",
        pdf(title, &tables, landscape),
    ))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        access::testing::{ROOT, USER, other_org, root, status, viewer},
        sso,
    };

    async fn text(pool: &PgPool, path: &str) -> (u16, String) {
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut claims = sso::tests::claims("superadmin", now + 60);
        // The same account as `root` signs in.
        claims["email"] = json!("superadmin@example.com");
        let ticket = sso::tests::sign(sso::tests::SECRET, &claims);
        let req = Request::get(path)
            .header(sso::HEADER, ticket)
            .body(Body::empty())
            .unwrap();
        let state = AppState {
            pool: pool.clone(),
            secret: sso::Secret::new(sso::tests::SECRET).unwrap(),
        };
        let res = crate::app(state).oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn board(pool: &PgPool) {
        let source = json!({ "name": "t", "uid": "t", "type": "testdata" });
        root(pool, "POST", "/api/datasources", source).await;
        let panel = json!({ "title": "Load (=1)", "type": "timeseries", "datasource": { "uid": "t" },
            "targets": [{ "refId": "A", "scenarioId": "random_walk" }] });
        let board = json!({ "dashboard": { "uid": "d1", "title": "Board", "panels": [panel] } });
        root(pool, "POST", "/api/dashboards/db", board).await;
    }

    #[sqlx::test]
    async fn reports_belong_to_admins_of_their_org(pool: PgPool) {
        board(&pool).await;
        viewer(&pool).await;
        let report = json!({ "name": "Weekly", "formats": ["pdf"], "dashboards": [{ "dashboard": { "uid": "d1" } }] });
        assert_eq!(status(&pool, "POST", "/api/reports", USER, report.clone()).await, 403);
        assert_eq!(status(&pool, "GET", "/api/reports", USER, Value::Null).await, 403);
        let id = root(&pool, "POST", "/api/reports", report.clone()).await["id"]
            .as_i64()
            .unwrap();
        let path = format!("/api/reports/{id}");
        assert_eq!(root(&pool, "GET", &path, Value::Null).await["name"], "Weekly");
        let found = root(&pool, "GET", "/api/reports/dashboards/d1", Value::Null).await;
        assert_eq!(found.as_array().map(Vec::len), Some(1));
        let mut renamed = report.clone();
        renamed["name"] = json!("Daily");
        root(&pool, "PUT", &path, renamed).await;
        assert_eq!(
            root(&pool, "GET", "/api/reports", Value::Null).await[0]["name"],
            "Daily"
        );
        let wrong = json!({ "name": "x", "dashboards": [{ "dashboard": { "uid": "none" } }] });
        assert_eq!(status(&pool, "POST", "/api/reports", ROOT, wrong).await, 404);

        other_org(&pool).await;
        for method in ["GET", "DELETE"] {
            assert_eq!(status(&pool, method, &path, ROOT, Value::Null).await, 404);
        }
        assert_eq!(status(&pool, "PUT", &path, ROOT, report).await, 404);
        assert_eq!(text(&pool, "/api/reports/render/csvs?dashboards=d1").await.0, 404);
    }

    #[sqlx::test]
    async fn dashboards_render_as_csv_and_pdf(pool: PgPool) {
        board(&pool).await;
        let (status, csv) = text(&pool, "/api/reports/render/csvs?dashboards=d1").await;
        assert!(status == 200 && csv.starts_with("Board / Load (=1) ("), "{csv}");
        assert!(csv.lines().count() > 3, "{csv}");
        let (status, pdf) = text(&pool, "/api/reports/render/pdfs?dashboards=d1&title=(x)").await;
        assert!(status == 200 && pdf.starts_with("%PDF-1.4") && pdf.ends_with("%%EOF\n"));
        assert!(pdf.contains("(\\(x\\)) '"), "{pdf}");
        let off = json!({ "pdfDashboardTitleEnabled": false, "pdfTimeRangeEnabled": false });
        root(&pool, "POST", "/api/reports/settings", off).await;
        let found = root(&pool, "GET", "/api/reports/settings", Value::Null).await;
        assert_eq!(found["pdfTimeRangeEnabled"], false);
        let (_, csv) = text(&pool, "/api/reports/render/csvs?dashboards=d1").await;
        assert!(csv.starts_with("Load (=1)\r\n"), "{csv}");
    }

    #[test]
    fn csv_cells_cannot_become_formulas() {
        assert_eq!(csv_cell("=1+1"), "'=1+1");
        assert_eq!(csv_cell("-2.5"), "-2.5");
        assert_eq!(csv_cell("a,\"b\""), "\"a,\"\"b\"\"\"");
    }
}
