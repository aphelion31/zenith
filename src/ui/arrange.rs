//! Dashboard contents, grouped in the same order as the dashboard layout.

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

use super::{Base, Shell, open, page, problem};
use crate::{AppState, dashboards::store, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new().route("/dashboard/arrange/{uid}", get(show))
}

struct Item {
    title: String,
    id: Option<u64>,
    selected: bool,
    row: bool,
    children: Vec<Item>,
}

struct Group {
    name: String,
    items: Vec<Item>,
}

fn contents(board: &Value, selected: Option<u64>) -> Vec<Group> {
    let mut panels: Vec<&Value> = board["panels"].as_array().into_iter().flatten().collect();
    panels.sort_by_key(|p| (p["gridPos"]["y"].as_u64(), p["gridPos"]["x"].as_u64()));
    let mut groups: Vec<Group> = Vec::new();
    let item = |p: &Value, row: bool| Item {
        title: p["title"].as_str().unwrap_or_default().to_owned(),
        id: p["id"].as_u64(),
        selected: p["id"].as_u64() == selected && selected.is_some(),
        row,
        children: Vec::new(),
    };
    for panel in panels {
        let name = panel["tab"].as_str().unwrap_or_default();
        let index = match groups.iter().position(|g| g.name == name) {
            Some(index) => index,
            None => {
                groups.push(Group {
                    name: name.to_owned(),
                    items: Vec::new(),
                });
                groups.len() - 1
            }
        };
        let group = &mut groups[index];
        if panel["type"] == "row" {
            let mut row = item(panel, true);
            let mut inside: Vec<&Value> = panel["panels"].as_array().into_iter().flatten().collect();
            inside.sort_by_key(|p| (p["gridPos"]["y"].as_u64(), p["gridPos"]["x"].as_u64()));
            row.children.extend(inside.into_iter().map(|p| item(p, false)));
            group.items.push(row);
        } else if let Some(row) = group.items.last_mut().filter(|p| p.row) {
            row.children.push(item(panel, false));
        } else {
            group.items.push(item(panel, false));
        }
    }
    groups
}

#[derive(Template)]
#[template(path = "arrange.html")]
struct Page {
    shell: Shell,
    title: String,
    back: String,
    groups: Vec<Group>,
}

async fn show(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "dashboards").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if let Err(error) = me.require_editor() {
        return problem(base, error.status());
    }
    let Json(found) = match store::one(me, State(pool), Path(uid.clone())).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    if found["meta"]["canEdit"] != true {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let board = &found["dashboard"];
    let view = Page {
        shell,
        title: board["title"].as_str().unwrap_or_default().to_owned(),
        back: base.url(&format!("/d/{uid}")),
        groups: contents(board, params.get("panel").and_then(|v| v.parse().ok())),
    };
    page(StatusCode::OK, &view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn contents_orders_rows_and_finds_collapsed_panels() {
        let board = json!({"panels": [
            {"id": 3, "title": "Later", "gridPos": {"y": 3}, "tab": "Main"},
            {"id": 1, "type": "row", "title": "Row", "gridPos": {"y": 1}, "tab": "Main",
             "panels": [{"id": 2, "title": "Inside", "gridPos": {"y": 2}}]},
            {"id": 4, "title": "Other", "tab": "Other", "gridPos": {"y": 4}}
        ]});
        let groups = contents(&board, Some(2));
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].items[0].children.len(), 2);
        assert!(groups[0].items[0].children[0].selected);
        assert_eq!(groups[0].items[0].children[1].id, Some(3));
        assert_eq!(groups[1].name, "Other");
    }
}
