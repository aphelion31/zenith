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
use crate::{
    AppState,
    dashboards::{search, store},
    error::Error,
    session::Session,
};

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

fn copy_panels(source: &Value, target: &mut Value, selected: &HashSet<u64>) -> Result<(), &'static str> {
    fn visit<'a>(items: &'a [Value], out: &mut Vec<&'a Value>) {
        for item in items {
            out.push(item);
            if let Some(inside) = item["panels"].as_array() {
                visit(inside, out);
            }
        }
    }
    let mut source_items = Vec::new();
    visit(
        source["panels"].as_array().ok_or("Dashboard has no panels")?,
        &mut source_items,
    );
    let mut copies = Vec::new();
    for id in selected {
        let found: Vec<_> = source_items.iter().filter(|p| p["id"].as_u64() == Some(*id)).collect();
        if found.len() != 1 || found[0]["type"] == "row" {
            return Err("Panel id is missing or ambiguous");
        }
    }
    for panel in source_items {
        if panel["type"] != "row" && panel["id"].as_u64().is_some_and(|id| selected.contains(&id)) {
            if panel["libraryPanel"].is_object() {
                return Err("Library panel is unavailable");
            }
            copies.push(panel.clone());
        }
    }
    let mut target_items = Vec::new();
    visit(
        target["panels"].as_array().ok_or("Dashboard has no panels")?,
        &mut target_items,
    );
    let mut next = target_items.iter().filter_map(|p| p["id"].as_u64()).max().unwrap_or(0);
    let has_rows = target_items.iter().any(|panel| panel["type"] == "row");
    let mut y = target_items
        .iter()
        .filter_map(|p| p["gridPos"]["y"].as_u64())
        .max()
        .unwrap_or(0)
        .saturating_add(100);
    let offset = u64::try_from(copies.len())
        .map_err(|_| "Too many panels")?
        .checked_mul(100)
        .ok_or("Panel position limit reached")?;
    for (index, panel) in copies.iter_mut().enumerate() {
        next = next.checked_add(1).ok_or("Panel id limit reached")?;
        panel["id"] = next.into();
        if let Some(map) = panel.as_object_mut() {
            map.remove("libraryPanel");
            map.remove("tab");
        }
        if !panel["gridPos"].is_object() {
            panel["gridPos"] = serde_json::json!({"x": 0, "w": 12, "h": 8});
        }
        panel["gridPos"]["y"] = if has_rows {
            (index as u64 * 100).into()
        } else {
            y.into()
        };
        y = y.saturating_add(100);
    }
    let panels = target["panels"].as_array_mut().ok_or("Dashboard has no panels")?;
    if has_rows {
        for panel in panels.iter_mut() {
            if !panel["gridPos"].is_object() {
                panel["gridPos"] = serde_json::json!({});
            }
            panel["gridPos"]["y"] = panel["gridPos"]["y"]
                .as_u64()
                .unwrap_or(0)
                .checked_add(offset)
                .ok_or("Panel position limit reached")?
                .into();
        }
        panels.splice(0..0, copies);
    } else {
        panels.extend(copies);
    }
    Ok(())
}

fn move_to_tab(board: &mut Value, selected: &HashSet<u64>, tab: &str) -> Result<(), &'static str> {
    let panels = board["panels"].as_array_mut().ok_or("Dashboard has no panels")?;
    if panels.iter().any(|p| p["type"] == "row") {
        return Err("Moving panels in dashboards with rows is not supported");
    }
    if !panels.iter().any(|p| p["tab"].as_str() == Some(tab)) || tab.is_empty() {
        return Err("Tab not found");
    }
    if selected
        .iter()
        .any(|id| panels.iter().filter(|p| p["id"].as_u64() == Some(*id)).count() != 1)
    {
        return Err("Panel id is missing or ambiguous");
    }
    for panel in panels {
        if panel["id"].as_u64().is_some_and(|id| selected.contains(&id)) {
            panel["tab"] = tab.into();
        }
    }
    Ok(())
}

fn group_row(board: &mut Value, selected: &HashSet<u64>, name: &str) -> Result<(), &'static str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 190 {
        return Err("Enter a row name");
    }
    let panels = board["panels"].as_array_mut().ok_or("Dashboard has no panels")?;
    if panels.iter().any(|p| p["type"] == "row") {
        return Err("Grouping in dashboards with rows is not supported");
    }
    if selected.is_empty()
        || selected
            .iter()
            .any(|id| panels.iter().filter(|p| p["id"].as_u64() == Some(*id)).count() != 1)
    {
        return Err("Panel id is missing or ambiguous");
    }
    let picked: Vec<_> = panels
        .iter()
        .filter(|p| p["id"].as_u64().is_some_and(|id| selected.contains(&id)))
        .collect();
    let tab = picked[0]["tab"].as_str().unwrap_or_default();
    if picked.iter().any(|p| p["tab"].as_str().unwrap_or_default() != tab) {
        return Err("Select panels in one tab");
    }
    let tab = tab.to_owned();
    let id = panels
        .iter()
        .filter_map(|p| p["id"].as_u64())
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("Panel id limit reached")?;
    let y = panels
        .iter()
        .filter_map(|p| p["gridPos"]["y"].as_u64())
        .max()
        .unwrap_or(0)
        .saturating_add(100);
    let mut inside = Vec::new();
    panels.retain(|p| {
        let keep = !p["id"].as_u64().is_some_and(|id| selected.contains(&id));
        if !keep {
            inside.push(p.clone());
        }
        keep
    });
    let mut row = serde_json::json!({"id":id,"type":"row","title":name,"collapsed":true,"gridPos":{"x":0,"y":y,"w":24,"h":1},"panels":inside});
    if !tab.is_empty() {
        row["tab"] = tab.into();
    }
    panels.push(row);
    Ok(())
}

#[derive(Default)]
struct History {
    past: Vec<i32>,
    future: Vec<i32>,
}

impl History {
    fn apply(&mut self, version: i32, restored: Option<i32>, message: &str) {
        match message {
            "Arrange undo" if self.past.len() > 1 && restored == self.past.get(self.past.len() - 2).copied() => {
                if let Some(old) = self.past.pop() {
                    self.future.push(old);
                }
            }
            "Arrange redo" if restored == self.future.last().copied() && restored.is_some() => {
                if let Some(next) = self.future.pop() {
                    self.past.push(next);
                }
            }
            _ => {
                self.past.push(version);
                self.future.clear();
            }
        }
    }
    fn targets(&self) -> (Option<i32>, Option<i32>) {
        (
            self.past.len().checked_sub(2).and_then(|i| self.past.get(i).copied()),
            self.future.last().copied(),
        )
    }
}

async fn history(pool: &PgPool, me: &Session, uid: &str) -> Result<History, Error> {
    let rows: Vec<(i32, Option<i32>, String)> = sqlx::query_as(
        "SELECT v.version, v.restored_from, v.message FROM dashboard_version v JOIN dashboard d ON d.id = v.dashboard_id WHERE d.org_id = $1 AND d.uid = $2 ORDER BY v.version")
        .bind(me.org_id).bind(uid).fetch_all(pool).await?;
    let retained: HashSet<i32> = rows.iter().map(|(version, _, _)| *version).collect();
    let mut history = History::default();
    for (version, restored, message) in rows {
        history.apply(version, restored, &message);
    }
    history.past.retain(|version| retained.contains(version));
    history.future.retain(|version| retained.contains(version));
    Ok(history)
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
    destinations: Vec<(String, String)>,
    undo: Option<i32>,
    redo: Option<i32>,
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
    let Json(found) = match store::one(me.clone(), State(pool.clone()), Path(uid.clone())).await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    if found["meta"]["canEdit"] != true {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let Json(hits) = match search::search(
        me.clone(),
        State(pool.clone()),
        Query(vec![
            ("permission".into(), "Edit".into()),
            ("type".into(), "dash-db".into()),
        ]),
    )
    .await
    {
        Ok(hits) => hits,
        Err(error) => return problem(base, error.status()),
    };
    let destinations = hits
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| {
            let id = hit["uid"].as_str()?;
            (id != uid).then(|| (id.to_owned(), hit["title"].as_str().unwrap_or_default().to_owned()))
        })
        .collect();
    let (undo, redo) = match history(&pool, &me, &uid).await {
        Ok(h) => h.targets(),
        Err(e) => return problem(base, e.status()),
    };
    let board = &found["dashboard"];
    let view = Page {
        shell,
        title: board["title"].as_str().unwrap_or_default().to_owned(),
        back: base.url(&format!("/d/{uid}")),
        action: base.url(&format!("/dashboard/arrange/{uid}")),
        version: board["version"].as_i64().unwrap_or_default(),
        groups: contents(board, params.get("panel").and_then(|v| v.parse().ok())),
        destinations,
        undo,
        redo,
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
        if operation == "undo" || operation == "redo" {
            let expected = form
                .get("version")
                .and_then(|v| v.parse::<i32>().ok())
                .ok_or(Error::new(StatusCode::BAD_REQUEST, "Version required"))?;
            let (undo, redo) = history(&pool, &me, &uid).await?.targets();
            let target = if operation == "undo" { undo } else { redo }
                .ok_or(Error::new(StatusCode::BAD_REQUEST, "No version to restore"))?;
            let message = if operation == "undo" {
                "Arrange undo"
            } else {
                "Arrange redo"
            };
            store::restore_checked(&pool, &me, &uid, target, expected, message).await?;
            return Ok(());
        }
        if !["duplicate", "remove", "copy", "move-tab", "group-row"].contains(&operation) {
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
        if operation == "copy" {
            if form
                .get("version")
                .and_then(|v| v.parse::<i64>().ok())
                .is_none_or(|version| Some(version) != dashboard["version"].as_i64())
            {
                return Err(Error::new(StatusCode::PRECONDITION_FAILED, "Dashboard changed"));
            }
            let target = form
                .get("destination")
                .filter(|v| *v != &uid)
                .ok_or(Error::new(StatusCode::BAD_REQUEST, "Choose a dashboard"))?;
            let Json(destination) = store::one(me.clone(), State(pool.clone()), Path(target.clone())).await?;
            if destination["meta"]["canEdit"] != true || destination["meta"]["provisioned"] == true {
                return Err(Error::new(StatusCode::FORBIDDEN, "Dashboard cannot be edited"));
            }
            let (mut to, folder): (Value, Option<i64>) =
                sqlx::query_as("SELECT data, folder_id FROM dashboard WHERE org_id = $1 AND uid = $2")
                    .bind(me.org_id)
                    .bind(target)
                    .fetch_one(&pool)
                    .await?;
            copy_panels(&dashboard, &mut to, &selected)
                .map_err(|message| Error::new(StatusCode::BAD_REQUEST, message))?;
            let save = store::Save {
                dashboard: to,
                folder_uid: None,
                folder_id: folder,
                message: Some("Copied panels".into()),
                overwrite: false,
            };
            let _ = store::save(me, State(pool), Json(save)).await?;
            return Ok(());
        }
        if operation == "group-row" {
            group_row(
                &mut dashboard,
                &selected,
                form.get("row-name").map(String::as_str).unwrap_or_default(),
            )
            .map_err(|message| Error::new(StatusCode::BAD_REQUEST, message))?;
        } else if operation == "move-tab" {
            move_to_tab(
                &mut dashboard,
                &selected,
                form.get("tab").map(String::as_str).unwrap_or_default(),
            )
            .map_err(|message| Error::new(StatusCode::BAD_REQUEST, message))?;
        } else {
            edit_panels(&mut dashboard, &selected, operation == "duplicate")
                .map_err(|message| Error::new(StatusCode::BAD_REQUEST, message))?;
        }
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

    #[test]
    fn copies_selected_panels_with_new_ids_and_refuses_library_links() {
        let source = json!({"panels": [{"type":"row", "panels":[
            {"id": 2, "type":"stat", "title":"Shared"}
        ]}]});
        let mut target = json!({"panels":[{"id": 10, "type":"stat"}]});
        copy_panels(&source, &mut target, &HashSet::from([2])).unwrap();
        assert_eq!(target["panels"][1]["id"], 11);
        assert_eq!(target["panels"][1]["title"], "Shared");
        assert!(target["panels"][1].get("libraryPanel").is_none());
        let mut linked = source.clone();
        linked["panels"][0]["panels"][0]["libraryPanel"] = json!({"uid":"secret"});
        assert!(copy_panels(&linked, &mut target, &HashSet::from([2])).is_err());
        let mut rows = json!({"panels":[{"type":"row", "id":3,"gridPos":{"y":0}}, {"id":4,"gridPos":{"y":1}}]});
        copy_panels(&source, &mut rows, &HashSet::from([2])).unwrap();
        assert_eq!(rows["panels"][0]["id"], 5);
        assert_eq!(rows["panels"][1]["type"], "row");
        assert!(rows["panels"][0]["gridPos"]["y"].as_u64() < rows["panels"][1]["gridPos"]["y"].as_u64());
    }

    #[test]
    fn moves_selected_panels_to_existing_tab() {
        let mut board = json!({"panels":[
            {"id":1,"type":"stat","title":"One","tab":"A","gridPos":{"y":0}},
            {"id":2,"type":"stat","title":"Two","tab":"B","gridPos":{"y":10}}
        ]});
        move_to_tab(&mut board, &HashSet::from([1]), "B").unwrap();
        assert_eq!(board["panels"][0]["tab"], "B");
        assert_eq!(board["panels"][1]["tab"], "B");
        let before = board.clone();
        assert!(move_to_tab(&mut board, &HashSet::from([1]), "missing").is_err());
        assert_eq!(board, before);
        let mut rows = json!({"panels":[{"id":3,"type":"row","tab":"B"}, {"id":1,"type":"stat","tab":"A"}]});
        let before = rows.clone();
        assert!(move_to_tab(&mut rows, &HashSet::from([1]), "B").is_err());
        assert_eq!(rows, before);
    }

    #[test]
    fn groups_selected_panels_without_losing_unselected_panels() {
        let mut board = json!({"panels":[
            {"id":1,"type":"stat","tab":"Main","gridPos":{"y":0}},
            {"id":2,"type":"stat","tab":"Main","gridPos":{"y":3}},
            {"id":3,"type":"stat","tab":"Main","gridPos":{"y":6}}
        ]});
        group_row(&mut board, &HashSet::from([1, 3]), "Group").unwrap();
        let items = board["panels"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1]["type"], "row");
        assert_eq!(items[1]["tab"], "Main");
        assert_eq!(items[1]["panels"].as_array().unwrap().len(), 2);
        assert_eq!(items[0]["id"], 2);
        let mut mixed = json!({"panels":[{"id":1,"tab":"A"},{"id":2,"tab":"B"}]});
        let before = mixed.clone();
        assert!(group_row(&mut mixed, &HashSet::from([1, 2]), "Group").is_err());
        assert_eq!(mixed, before);
    }

    #[test]
    fn history_undo_redo_and_new_edit_clear_redo() {
        let mut state = History::default();
        state.apply(1, None, "");
        state.apply(2, None, "");
        state.apply(3, None, "");
        assert_eq!(state.targets(), (Some(2), None));
        state.apply(4, Some(2), "Arrange undo");
        assert_eq!(state.targets(), (Some(1), Some(3)));
        state.apply(5, Some(1), "Arrange undo");
        assert_eq!(state.targets(), (None, Some(2)));
        state.apply(6, Some(2), "Arrange redo");
        assert_eq!(state.targets(), (Some(1), Some(3)));
        state.apply(7, None, "Edited");
        assert_eq!(state.targets(), (Some(2), None));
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
            send(&pool, "superadmin", path, Some("version=2&operation=undo"))
                .await
                .0,
            303
        );
        let undone = root(&pool, "GET", "/api/dashboards/uid/arrange-test", json!(null)).await;
        assert_eq!(undone["dashboard"]["panels"].as_array().unwrap().len(), 1);
        assert_eq!(
            send(&pool, "superadmin", path, Some("version=2&operation=redo"))
                .await
                .0,
            412
        );
        assert_eq!(
            send(&pool, "superadmin", path, Some("version=3&operation=redo"))
                .await
                .0,
            303
        );
        root(
            &pool,
            "POST",
            "/api/dashboards/db",
            json!({"dashboard": {
                "uid": "arrange-target", "title": "Target", "panels": []
            }}),
        )
        .await;
        assert_eq!(
            send(
                &pool,
                "superadmin",
                path,
                Some("version=4&panel-1=1&operation=copy&destination=arrange-target")
            )
            .await
            .0,
            303
        );
        let target = root(&pool, "GET", "/api/dashboards/uid/arrange-target", json!(null)).await;
        assert_eq!(target["dashboard"]["panels"][0]["title"], "One");
        assert_eq!(
            send(
                &pool,
                "superadmin",
                path,
                Some("version=4&panel-1=1&operation=group-row&row-name=First")
            )
            .await
            .0,
            303
        );
        let grouped = root(&pool, "GET", "/api/dashboards/uid/arrange-test", json!(null)).await;
        assert_eq!(grouped["dashboard"]["panels"][1]["panels"][0]["id"], 1);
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
