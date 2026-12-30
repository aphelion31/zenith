//! Makes a snapshot of a dashboard as it is shown: every panel is drawn once, on the server and
//! with the rights of whoever asks, and only what was drawn is kept beside a copy without queries
//! and variables.
//! Main functions: router, stored. Side effects: inserts into `snapshot`.

use serde::{Deserialize, Serialize};

use super::*;

/// What a snapshot keeps of one panel. Written only by this page, so its `html` is our own.
#[derive(Serialize, Deserialize)]
pub(in crate::ui) struct Frozen {
    title: String,
    heading: Option<String>,
    at: [u64; 4],
    width: u64,
    html: String,
    errors: Vec<String>,
    notes: Vec<String>,
    /// A row heading, and whether its panels were shown.
    row: Option<bool>,
}

const LIFETIMES: [(u32, &str); 4] = [
    (0, "Never"),
    (3600, "In an hour"),
    (86_400, "In a day"),
    (604_800, "In a week"),
];

#[derive(Template)]
#[template(path = "snapshot_new.html")]
struct NewPage {
    shell: Shell,
    board: String,
    back: String,
    action: String,
    lifetimes: [(u32, &'static str); 4],
    /// The time range and variables of the page it was opened from.
    kept: Vec<(String, String)>,
    /// The links to the snapshot just made: to open it and to delete it.
    made: Option<(String, String)>,
}

#[derive(Template)]
#[template(path = "snapshot.html")]
struct StoredPage {
    shell: Shell,
    title: String,
    created: String,
    error: String,
    can_delete: bool,
    sheet: String,
    auto: bool,
    panels: Vec<PanelView>,
}

pub(super) fn router() -> Router<AppState> {
    Router::new().route("/d/{uid}/snapshot", get(form).post(make))
}

async fn form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    page_of(base, pool, me, uid, pairs, false).await
}

async fn make(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Response {
    page_of(base, pool, me, uid, pairs, true).await
}

async fn page_of(
    base: Base,
    pool: PgPool,
    me: Result<Session, Error>,
    uid: String,
    pairs: Vec<(String, String)>,
    make: bool,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if let Err(error) = me.require_editor() {
        return problem(base, error.status());
    }
    let mut found = match load(&pool, &me, uid.clone()).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    if let Err(error) = library::expand(&pool, &me, &mut found["dashboard"]).await {
        return problem(base, Error::from(error).status());
    }
    crate::data::query::borrow_panels(&mut found["dashboard"]);
    let board = &found["dashboard"];
    let asked = |name: &str| pairs.iter().find(|p| p.0 == name).map_or("", |p| p.1.as_str());
    let made = if make {
        let title = match asked("title").trim() {
            "" => text(&board["title"]),
            typed => typed.to_owned(),
        };
        let lifetime = asked("expires").parse().unwrap_or(0);
        let lifetime = if LIFETIMES.iter().any(|l| l.0 == lifetime) {
            lifetime
        } else {
            0
        };
        match keep(&base, &pool, &me, board, &uid, &pairs, (&title, lifetime)).await {
            Ok((key, delete_key)) => Some((
                base.url(&format!("/dashboard/snapshot/{key}")),
                base.url(&format!("/api/snapshots-delete/{delete_key}")),
            )),
            Err(error) => return problem(base, error.status()),
        }
    } else {
        None
    };
    page(
        StatusCode::OK,
        &NewPage {
            shell,
            board: text(&board["title"]),
            back: base.url(&format!("/d/{uid}")),
            action: base.url(&format!("/d/{uid}/snapshot")),
            lifetimes: LIFETIMES,
            kept: pairs
                .iter()
                .filter(|p| !matches!(p.0.as_str(), "title" | "expires"))
                .cloned()
                .collect(),
            made,
        },
    )
}

/// Draws the panels and stores them. Returns the keys to open and to delete the snapshot.
async fn keep(
    base: &Base,
    pool: &PgPool,
    me: &Session,
    board: &Value,
    uid: &str,
    pairs: &[(String, String)],
    (title, lifetime): (&str, u32),
) -> Result<(String, String), Error> {
    let params: HashMap<String, String> = pairs.iter().cloned().collect();
    let zone = zone(pool, me, board).await?;
    let range = when(&params, board, now_ms(), zone).range;
    let vars = variables::resolve(pool, me, board, pairs, range)
        .await
        .map_err(Error::from)?;
    let (_, events) = events::load(pool, me, uid, board, &vars, range, &params).await;
    let page = table::Page {
        query: pairs.to_vec(),
        root: Some(base.url("")),
        ..table::Page::default()
    };
    let about = json!({ "base": base.url(""), "uid": uid });
    let (mut views, mut copies) = (Vec::new(), Vec::new());
    for (i, placed) in layout::arrange(board, &vars, &params, MAX_PANELS, range)
        .into_iter()
        .enumerate()
    {
        if placed.hidden {
            continue;
        }
        let mut panel = placed.panel;
        panel["__page"] = about.clone();
        let kind = text(&panel["type"]);
        let id = panel["id"].as_i64();
        let marks: Vec<Event> = events.iter().filter(|e| e.shows_on(id)).cloned().collect();
        let account = (me.account_id, me.org_role.clone());
        let copy = json!({ "id": panel["id"], "type": panel["type"], "title": panel["title"],
                           "gridPos": panel["gridPos"] });
        let shown = (marks.as_slice(), &page);
        let mut view = draw_marked(pool.clone(), me.org_id, account, panel, range, format!("p{i}"), shown).await;
        if placed.rule.is_some_and(|rule| !rule.shows(view.has_data)) {
            continue;
        }
        view.row = placed.row;
        // Whoever opens the copy may not be allowed to read the files.
        view.html = files::inline(pool, me.org_id, view.html, false).await;
        // Live messages keep coming, which a stored copy must not.
        if kind == "live" {
            view.html = String::new();
            view.notes.push("Live messages are not part of a snapshot.".into());
        }
        copies.push(copy);
        views.push(view);
    }
    float_up(&mut views);
    let frozen: Vec<Frozen> = views
        .into_iter()
        .map(|v| Frozen {
            title: v.title,
            heading: v.heading,
            at: v.at,
            width: v.width,
            html: v.html,
            errors: v.errors,
            notes: v.notes,
            row: v.row.map(|r| r.1),
        })
        .collect();
    let copy = json!({ "uid": uid, "title": title, "panels": copies,
                       "time": { "from": range.from.to_string(), "to": range.to.to_string() } });
    Ok(sqlx::query_as(
        "INSERT INTO snapshot (org_id, name, data, panels, expires_at)
         VALUES ($1, $2, $3, $4, CASE WHEN $5 > 0 THEN now() + make_interval(secs => $5) END)
         RETURNING key, delete_key",
    )
    .bind(me.org_id)
    .bind(title)
    .bind(copy)
    .bind(sqlx::types::Json(frozen))
    .bind(f64::from(lifetime))
    .fetch_one(pool)
    .await?)
}

/// The drawn panels of a snapshot, `None` for one made through the API. The caller has already
/// checked that this person may see it.
pub(in crate::ui) async fn frozen(pool: &PgPool, org_id: i64, key: &str) -> Result<Option<Vec<Frozen>>, Error> {
    let found: Option<sqlx::types::Json<Vec<Frozen>>> =
        sqlx::query_scalar("SELECT panels FROM snapshot WHERE org_id = $1 AND key = $2")
            .bind(org_id)
            .bind(key)
            .fetch_one(pool)
            .await?;
    Ok(found.map(|found| found.0))
}

/// The page of a snapshot with drawn panels.
pub(in crate::ui) fn stored(
    base: &Base,
    shell: Shell,
    status: StatusCode,
    frozen: Vec<Frozen>,
    (title, created): (String, String),
    (can_delete, error): (bool, String),
) -> Response {
    let panels: Vec<PanelView> = frozen
        .into_iter()
        .map(|f| PanelView {
            about: String::new(),
            width: f.width,
            at: f.at,
            heading: f.heading,
            title: f.title,
            html: f.html,
            errors: f.errors,
            notes: f.notes,
            edit: None,
            // A stored row cannot be opened or closed, its link only stays in place.
            row: f.row.map(|open| (String::new(), open)),
            links: Vec::new(),
            alone: None,
            grows: false,
            has_data: None,
            actions: Vec::new(),
            explore: None,
            fields: Vec::new(),
        })
        .collect();
    page(
        status,
        &StoredPage {
            shell,
            title,
            created,
            error,
            can_delete,
            sheet: placing(base, &panels),
            auto: false,
            panels,
        },
    )
}
