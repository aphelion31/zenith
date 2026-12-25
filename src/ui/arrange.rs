//! Dashboard contents, grouped in the same order as the dashboard layout.

use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use serde_json::Value;
use sqlx::PgPool;

use super::{Base, Shell, open, page, problem};
use crate::{AppState, dashboards::store, error::Error, session::Session};

pub fn router() -> Router<AppState> {
    Router::new().route("/dashboard/arrange/{uid}", get(show).post(change))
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
    query: String,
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
                    query: if name.is_empty() {
                        String::new()
                    } else {
                        format!("&dtab={}", super::dashboards::encode(name))
                    },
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

/// Duplicate or remove selected panels, including panels held by collapsed rows.
fn edit_panels(board: &mut Value, selected: &HashSet<u64>, duplicate: bool) -> Result<(), &'static str> {
    fn count(panels: &[Value], id: u64) -> usize {
        panels
            .iter()
            .map(|panel| {
                usize::from(panel["id"].as_u64() == Some(id))
                    + panel["panels"].as_array().map_or(0, |inside| count(inside, id))
            })
            .sum()
    }
    fn maximum(panels: &[Value]) -> u64 {
        panels
            .iter()
            .map(|p| {
                p["id"]
                    .as_u64()
                    .unwrap_or(0)
                    .max(p["panels"].as_array().map_or(0, |inside| maximum(inside)))
            })
            .max()
            .unwrap_or(0)
    }
    fn apply(
        panels: &mut Vec<Value>,
        selected: &HashSet<u64>,
        duplicate: bool,
        next: &mut u64,
    ) -> Result<(), &'static str> {
        let mut result = Vec::new();
        for mut panel in std::mem::take(panels) {
            if let Some(inside) = panel["panels"].as_array_mut() {
                apply(inside, selected, duplicate, next)?;
            }
            let picked = panel["type"] != "row" && panel["id"].as_u64().is_some_and(|id| selected.contains(&id));
            if !picked || duplicate {
                result.push(panel.clone());
            }
            if picked && duplicate {
                *next = next.checked_add(1).ok_or("Panel id limit reached")?;
                panel["id"] = (*next).into();
                result.push(panel);
            }
        }
        *panels = result;
        Ok(())
    }
    let panels = board["panels"].as_array_mut().ok_or("Dashboard has no panels")?;
    if selected.iter().any(|id| count(panels, *id) != 1) {
        return Err("Panel id is missing or ambiguous");
    }
    let mut next = maximum(panels);
    apply(panels, selected, duplicate, &mut next)
}

#[derive(Template)]
#[template(path = "arrange.html")]
struct Page {
    shell: Shell,
    title: String,
    back: String,
    action: String,
    version: i64,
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
        action: base.url(&format!("/dashboard/arrange/{uid}")),
        version: board["version"].as_i64().unwrap_or_default(),
        groups: contents(board, params.get("panel").and_then(|v| v.parse().ok())),
    };
    page(StatusCode::OK, &view)
}

async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Path(uid): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let done = async {
        let me = me?;
        me.require_editor()?;
        let Json(found) = store::one(me.clone(), State(pool.clone()), Path(uid.clone())).await?;
        if found["meta"]["canEdit"] != true || found["meta"]["provisioned"] == true {
            return Err(Error::new(StatusCode::FORBIDDEN, "Dashboard cannot be edited"));
        }
        let operation = form.get("operation").map(String::as_str).unwrap_or_default();
        if operation != "duplicate" && operation != "remove" {
            return Err(Error::new(StatusCode::BAD_REQUEST, "Unknown action"));
        }
        if operation == "remove" && !form.contains_key("confirm") {
            return Err(Error::new(StatusCode::BAD_REQUEST, "Confirm removal"));
        }
        let selected: HashSet<u64> = form
            .keys()
            .filter_map(|key| key.strip_prefix("panel-")?.parse().ok())
            .collect();
        if selected.is_empty() {
            return Err(Error::new(StatusCode::BAD_REQUEST, "Select a panel"));
        }
        // Read the stored model, not the API's shared-variable-expanded view.
        let (mut dashboard, folder_id): (Value, Option<i64>) =
            sqlx::query_as("SELECT data, folder_id FROM dashboard WHERE org_id = $1 AND uid = $2")
                .bind(me.org_id)
                .bind(&uid)
                .fetch_one(&pool)
                .await?;
        edit_panels(&mut dashboard, &selected, operation == "duplicate")
            .map_err(|message| Error::new(StatusCode::BAD_REQUEST, message))?;
        dashboard["version"] = form.get("version").and_then(|v| v.parse::<i64>().ok()).into();
        let save = store::Save {
            dashboard,
            folder_uid: None,
            folder_id,
            message: Some("Arranged panels".into()),
            overwrite: false,
        };
        let _ = store::save(me, State(pool), Json(save)).await?;
        Ok::<_, Error>(())
    };
    match done.await {
        Ok(()) => Redirect::to(&base.url(&format!("/dashboard/arrange/{uid}"))).into_response(),
        Err(error) => problem(base, error.status()),
    }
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

    #[test]
    fn duplicates_and_removes_panels_inside_collapsed_rows() {
        let mut board = json!({"panels": [
            {"id": 9, "type": "row", "panels": [{"id": 2, "title": "A"}]},
            {"id": 4, "title": "B"}
        ]});
        edit_panels(&mut board, &HashSet::from([2, 4]), true).unwrap();
        assert_eq!(board["panels"][0]["panels"][1]["id"], 10);
        assert_eq!(board["panels"][2]["id"], 11);
        edit_panels(&mut board, &HashSet::from([2, 11]), false).unwrap();
        assert_eq!(board["panels"][0]["panels"][0]["id"], 10);
        assert_eq!(board["panels"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn refuses_ambiguous_or_missing_ids_without_changing_the_board() {
        let mut board = json!({"panels": [{"id": 2}, {"id": 2}]});
        let before = board.clone();
        assert!(edit_panels(&mut board, &HashSet::from([2]), false).is_err());
        assert!(edit_panels(&mut board, &HashSet::from([3]), false).is_err());
        assert_eq!(board, before);
    }

    #[sqlx::test]
    async fn selected_panels_save_as_versions_and_removal_requires_confirmation(pool: PgPool) {
        use crate::access::testing::root;
        use crate::ui::dashboards::tests::send;

        root(
            &pool,
            "POST",
            "/api/dashboards/db",
            json!({"dashboard": {
                "uid": "arrange-test", "title": "Arrange", "panels": [{"id": 1, "title": "One", "type": "stat"}]
            }}),
        )
        .await;
        let path = "/dashboard/arrange/arrange-test";
        let (status, _, html) = send(&pool, "superadmin", path, None).await;
        assert_eq!(status, 200);
        assert!(html.contains("panel-1"));
        assert_eq!(
            send(&pool, "superadmin", path, Some("version=1&panel-1=1&operation=remove"))
                .await
                .0,
            400
        );
        assert_eq!(
            send(
                &pool,
                "superadmin",
                path,
                Some("version=1&panel-1=1&operation=duplicate")
            )
            .await
            .0,
            303
        );
        let saved = root(&pool, "GET", "/api/dashboards/uid/arrange-test", json!(null)).await;
        assert_eq!(saved["dashboard"]["panels"].as_array().unwrap().len(), 2);
        assert_eq!(saved["dashboard"]["version"], 2);
        assert_eq!(
            send(
                &pool,
                "superadmin",
                path,
                Some("version=1&panel-1=1&confirm=yes&operation=remove")
            )
            .await
            .0,
            412
        );
    }
}
