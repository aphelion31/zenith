//! The notification policy tree: which alerts go to which contact point, and how often.
//! A policy is addressed by the positions on the way to it, such as `1.0`, empty for the top one.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash as _, Hasher as _},
};

use askama::Template;
use axum::{
    Extension, Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse as _, Redirect, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Base, Shell, contacts, encode, every, open, page, problem, text, timings};
use crate::{
    alerting::{
        policies::{self, Policy},
        routing::{Matcher, Route},
    },
    error::Error,
    session::Session,
};

const CHANGED: Error = Error::new(
    StatusCode::CONFLICT,
    "The policies were changed meanwhile. Look at them again, then repeat your change",
);

struct Node {
    at: String,
    depth: usize,
    /// Empty for the top policy.
    matchers: Vec<String>,
    receiver: String,
    own_receiver: bool,
    group_by: String,
    own_group: bool,
    /// (name, value, set here)
    timings: [(&'static str, String, bool); 3],
    muted: String,
    active: String,
    proceed: bool,
    first: bool,
    last: bool,
}

#[derive(Template)]
#[template(path = "alerting_policies.html")]
struct Tree {
    shell: Shell,
    /// (for an address, name) of the named trees.
    trees: Vec<(String, String)>,
    name: String,
    query: String,
    search: String,
    nodes: Vec<Node>,
    version: String,
    can_edit: bool,
    error: String,
}

fn matcher((label, operator, value): &(String, String, String)) -> String {
    format!("{label}{operator}\"{value}\"")
}

/// Walks the stored tree next to its checked form, which knows the inherited values.
fn walk(policy: &Policy, route: &Route, at: &str, depth: usize, place: (bool, bool), out: &mut Vec<Node>) {
    out.push(Node {
        at: at.to_owned(),
        depth,
        matchers: policy.object_matchers.iter().map(matcher).collect(),
        receiver: route.receiver.clone(),
        own_receiver: !policy.receiver.is_empty(),
        group_by: route.group_by.join(", "),
        own_group: !policy.group_by.is_empty(),
        timings: [
            ("First message after", every(route.wait), !policy.group_wait.is_empty()),
            (
                "Changes every",
                every(route.interval),
                !policy.group_interval.is_empty(),
            ),
            ("Repeats every", every(route.repeat), !policy.repeat_interval.is_empty()),
        ],
        muted: policy.mute_time_intervals.join(", "),
        active: policy.active_time_intervals.join(", "),
        proceed: policy.proceed,
        first: place.0,
        last: place.1,
    });
    let children = policy.routes.iter().zip(&route.routes).enumerate();
    for (i, (child, route)) in children {
        let at = match at {
            "" => i.to_string(),
            at => format!("{at}.{i}"),
        };
        let place = (i == 0, i + 1 == policy.routes.len());
        walk(child, route, &at, depth + 1, place, out);
    }
}

/// Tells whether the tree is still the one a form was made from, so positions mean the same.
fn version(tree: &Value) -> String {
    let mut hasher = DefaultHasher::new();
    tree.to_string().hash(&mut hasher);
    format!("{:x}", hasher.finish())
}

/// The tree with this name, empty for the default one.
async fn tree(pool: &PgPool, me: &Session, name: &str) -> Result<(Policy, Value), Error> {
    let Json(tree) = match name {
        "" => policies::read(me.clone(), State(pool.clone())).await?,
        name => policies::read_named(me.clone(), State(pool.clone()), Path(name.to_owned())).await?,
    };
    let value = serde_json::to_value(&tree).unwrap_or_default();
    Ok((tree, value))
}

fn node<'a>(tree: &'a mut Value, at: &str) -> Option<&'a mut Value> {
    at.split('.')
        .filter(|step| !step.is_empty())
        .try_fold(tree, |node, step| {
            node.get_mut("routes")?.get_mut(step.parse::<usize>().ok()?)
        })
}

/// The page of the tree with this name.
fn address(base: &Base, name: &str) -> String {
    match name {
        "" => base.url("/alerting/policies"),
        name => base.url(&format!("/alerting/policies?tree={}", encode(name))),
    }
}

async fn listing(
    base: Base,
    pool: PgPool,
    me: Session,
    shell: Shell,
    name: String,
    search: String,
    refused: Option<Error>,
) -> Response {
    let trees = match policies::named(&pool, me.org_id).await {
        Ok(found) => found.into_iter().map(|(name, _)| (encode(&name), name)).collect(),
        Err(error) => return problem(base, Error::from(error).status()),
    };
    let (policy, value) = match tree(&pool, &me, &name).await {
        Ok(tree) => tree,
        Err(error) => return problem(base, error.status()),
    };
    let Ok(route) = policy.compile() else {
        return problem(base, StatusCode::INTERNAL_SERVER_ERROR);
    };
    let mut nodes = Vec::new();
    walk(&policy, &route, "", 0, (true, true), &mut nodes);
    let term = search.trim().to_lowercase();
    if !term.is_empty() {
        nodes.retain(|node| {
            node.receiver.to_lowercase().contains(&term)
                || node
                    .matchers
                    .iter()
                    .any(|matcher| matcher.to_lowercase().contains(&term))
        });
    }
    let status = refused.as_ref().map_or(StatusCode::OK, Error::status);
    page(
        status,
        &Tree {
            shell,
            trees,
            query: encode(&name),
            search,
            name,
            nodes,
            version: version(&value),
            can_edit: me.require_editor().is_ok(),
            error: refused.map(|e| e.to_string()).unwrap_or_default(),
        },
    )
}

pub(super) async fn list(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let name = params.get("tree").cloned().unwrap_or_default();
    match open(&base, &pool, me, "alerts").await {
        Ok((shell, me)) => {
            listing(
                base,
                pool,
                me,
                shell,
                name,
                params.get("q").cloned().unwrap_or_default(),
                None,
            )
            .await
        }
        Err(status) => problem(base, status),
    }
}

/// Writes a changed tree through the API, which checks it.
async fn store(pool: PgPool, me: Session, name: &str, tree: Value) -> Result<(), Error> {
    if name.is_empty() {
        let (_, old) = self::tree(&pool, &me, "").await?;
        crate::alerting::provenance::imported_unchanged(&pool, me.org_id, &old, &tree).await?;
    }
    let tree: Policy = serde_json::from_value(tree)
        .map_err(|_| Error::new(StatusCode::BAD_REQUEST, "The policy could not be read"))?;
    if name.is_empty() {
        crate::alerting::provenance::unlocked(&pool, me.org_id, "policy", "").await?;
    }
    let _ = match name {
        "" => policies::save(me, State(pool), Json(tree)).await?,
        name => policies::save_named(me, State(pool), Path(name.to_owned()), Json(tree)).await?,
    };
    Ok(())
}

/// Delete, move among its siblings, or reset the whole tree.
async fn apply(pool: PgPool, me: Session, form: &HashMap<String, String>) -> Result<(), Error> {
    let field = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();
    let name = field("tree");
    match field("action") {
        // A new tree starts with the contact point of the default one.
        "add" => {
            let new = field("new_tree").trim();
            let (default, _) = tree(&pool, &me, "").await?;
            if policies::read_named(me.clone(), State(pool.clone()), Path(new.to_owned()))
                .await
                .is_ok()
            {
                return Err(Error::new(StatusCode::CONFLICT, "A tree with this name exists"));
            }
            return store(pool, me, new, json!({ "receiver": default.receiver })).await;
        }
        "remove" => {
            policies::remove_named(me, State(pool), Path(name.to_owned())).await?;
            return Ok(());
        }
        _ => {}
    }
    let (_, mut value) = tree(&pool, &me, name).await?;
    if version(&value) != field("version") {
        return Err(CHANGED);
    }
    let action = field("action");
    if action == "reset" {
        crate::alerting::provenance::unlocked(&pool, me.org_id, "policy", "").await?;
        crate::alerting::provenance::imported_unchanged(&pool, me.org_id, &value, &Value::Null).await?;
        let _ = policies::reset(me, State(pool)).await?;
        return Ok(());
    }
    let at = field("at");
    let (parent, last) = at.rsplit_once('.').unwrap_or(("", at));
    let routes = node(&mut value, parent).and_then(|p| p.get_mut("routes")?.as_array_mut());
    let (Some(routes), Ok(i)) = (routes, last.parse::<usize>()) else {
        return Err(CHANGED);
    };
    match action {
        "delete" if i < routes.len() => {
            routes.remove(i);
        }
        "up" if i > 0 && i < routes.len() => routes.swap(i, i - 1),
        "down" if i + 1 < routes.len() => routes.swap(i, i + 1),
        _ => return Err(CHANGED),
    }
    store(pool, me, name, value).await
}

pub(super) async fn change(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match open(&base, &pool, me, "alerts").await {
        Ok(opened) => opened,
        Err(status) => return problem(base, status),
    };
    if me.require_editor().is_err() {
        return problem(base, StatusCode::FORBIDDEN);
    }
    let field = |name: &str| form.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
    // Where to go back to: the new tree, the default one after a removal, else the same.
    let (name, after) = match field("action").as_str() {
        "add" => (String::new(), field("new_tree")),
        "remove" => (field("tree"), String::new()),
        _ => (field("tree"), field("tree")),
    };
    match apply(pool.clone(), me.clone(), &form).await {
        Ok(()) => Redirect::to(&address(&base, &after)).into_response(),
        Err(error) => listing(base, pool, me, shell, name, String::new(), Some(error)).await,
    }
}

#[derive(Default)]
struct Draft {
    receiver: String,
    matchers: String,
    group_by: String,
    wait: String,
    interval: String,
    repeat: String,
    muted: Vec<String>,
    active: Vec<String>,
    proceed: bool,
}

impl Draft {
    fn of(policy: &Value) -> Self {
        let Ok(policy) = serde_json::from_value::<Policy>(policy.clone()) else {
            return Self::default();
        };
        Self {
            matchers: policy.object_matchers.iter().map(|m| matcher(m) + "\n").collect(),
            group_by: policy.group_by.join(", "),
            receiver: policy.receiver,
            wait: policy.group_wait,
            interval: policy.group_interval,
            repeat: policy.repeat_interval,
            muted: policy.mute_time_intervals,
            active: policy.active_time_intervals,
            proceed: policy.proceed,
        }
    }

    fn posted(form: &HashMap<String, String>) -> Self {
        let field = |name: &str| form.get(name).map(|v| v.trim().to_owned()).unwrap_or_default();
        // Checkboxes come as `mute0`, `mute1` and so on, the unchecked ones are absent.
        let checked = |name: &str| -> Vec<String> {
            let mut found: Vec<(&String, &String)> = form.iter().filter(|(k, _)| k.starts_with(name)).collect();
            found.sort();
            found.into_iter().map(|(_, v)| v.clone()).collect()
        };
        Self {
            receiver: field("receiver"),
            matchers: field("matchers"),
            group_by: field("group_by"),
            wait: field("wait"),
            interval: field("interval"),
            repeat: field("repeat"),
            muted: checked("mute"),
            active: checked("active"),
            proceed: form.contains_key("proceed"),
        }
    }

    /// Writes the fields into a stored policy, its children stay. The top policy's form shows
    /// no matchers, timings or `continue`, so those stay too.
    fn write(&self, policy: &mut Value, top: bool) -> Result<(), String> {
        let matchers = self
            .matchers
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                Matcher::split(line)
                    .map(|(l, o, v)| json!([l, o, v]))
                    .ok_or_else(|| format!("{line}: a matcher looks like team=\"db\", with =, !=, =~ or !~"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let group_by: Vec<&str> = self
            .group_by
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        for (name, value) in [
            ("receiver", json!(self.receiver)),
            ("group_by", json!(group_by)),
            ("group_wait", json!(self.wait)),
            ("group_interval", json!(self.interval)),
            ("repeat_interval", json!(self.repeat)),
        ] {
            policy[name] = value;
        }
        if top {
            return Ok(());
        }
        for (name, value) in [
            ("object_matchers", json!(matchers)),
            ("mute_time_intervals", json!(self.muted)),
            ("active_time_intervals", json!(self.active)),
            ("continue", json!(self.proceed)),
        ] {
            policy[name] = value;
        }
        Ok(())
    }
}

/// Where the form points: an existing policy, or a new child of one.
struct Target {
    tree: String,
    at: String,
    new: bool,
}

#[derive(Template)]
#[template(path = "alerting_policy.html")]
struct Editor {
    shell: Shell,
    tree: String,
    at: String,
    new: bool,
    top: bool,
    version: String,
    draft: Draft,
    receivers: Vec<String>,
    /// (name, mutes, only active)
    timings: Vec<(String, bool, bool)>,
    error: String,
}

#[allow(clippy::too_many_arguments)]
async fn editor(
    base: Base,
    pool: PgPool,
    me: Session,
    shell: Shell,
    target: Target,
    version: String,
    draft: Draft,
    error: String,
    status: StatusCode,
) -> Response {
    let found = async {
        let points = contacts::all(&pool, &me).await?;
        let timings = timings::all(&pool, &me).await?;
        Ok::<_, Error>((points, timings))
    };
    let (points, found) = match found.await {
        Ok(found) => found,
        Err(error) => return problem(base, error.status()),
    };
    let mut receivers: Vec<String> = points.iter().map(|p| text(&p["name"])).collect();
    receivers.push(draft.receiver.clone());
    receivers.retain(|name| !name.is_empty());
    receivers.sort();
    receivers.dedup();
    let timings = found
        .iter()
        .map(|timing| {
            let name = text(&timing["name"]);
            let (muted, active) = (draft.muted.contains(&name), draft.active.contains(&name));
            (name, muted, active)
        })
        .collect();
    let top = !target.new && target.at.is_empty();
    page(
        status,
        &Editor {
            shell,
            tree: target.tree,
            at: target.at,
            new: target.new,
            top,
            version,
            draft,
            receivers,
            timings,
            error,
        },
    )
}

async fn editor_of(base: &Base, pool: &PgPool, me: Result<Session, Error>) -> Result<(Shell, Session), StatusCode> {
    let (shell, me) = open(base, pool, me, "alerts").await?;
    me.require_editor().map_err(|e| e.status())?;
    Ok((shell, me))
}

pub(super) async fn form(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let name = params.get("tree").cloned().unwrap_or_default();
    let (_, mut value) = match tree(&pool, &me, &name).await {
        Ok(tree) => tree,
        Err(error) => return problem(base, error.status()),
    };
    let version = version(&value);
    let target = match params.get("parent") {
        Some(parent) => Target {
            tree: name,
            at: parent.clone(),
            new: true,
        },
        None => Target {
            tree: name,
            at: params.get("at").cloned().unwrap_or_default(),
            new: false,
        },
    };
    let Some(found) = node(&mut value, &target.at) else {
        return problem(base, StatusCode::NOT_FOUND);
    };
    let draft = match target.new {
        true => Draft::default(),
        false => Draft::of(found),
    };
    editor(
        base,
        pool,
        me,
        shell,
        target,
        version,
        draft,
        String::new(),
        StatusCode::OK,
    )
    .await
}

pub(super) async fn save(
    Extension(base): Extension<Base>,
    State(pool): State<PgPool>,
    me: Result<Session, Error>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let (shell, me) = match editor_of(&base, &pool, me).await {
        Ok(ready) => ready,
        Err(status) => return problem(base, status),
    };
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let name = field("tree");
    let (_, mut value) = match tree(&pool, &me, &name).await {
        Ok(tree) => tree,
        Err(error) => return problem(base, error.status()),
    };
    let target = Target {
        tree: name.clone(),
        at: field("at"),
        new: form.contains_key("new"),
    };
    let loaded = field("version");
    let draft = Draft::posted(&form);
    let done = async {
        if version(&value) != loaded {
            return Err((CHANGED.status(), CHANGED.to_string()));
        }
        let bad = |problem| (StatusCode::BAD_REQUEST, problem);
        let found = node(&mut value, &target.at).ok_or_else(|| (CHANGED.status(), CHANGED.to_string()))?;
        if target.new {
            let mut child = json!({});
            draft.write(&mut child, false).map_err(bad)?;
            if !found["routes"].is_array() {
                found["routes"] = json!([]);
            }
            if let Some(routes) = found["routes"].as_array_mut() {
                routes.push(child);
            }
        } else {
            draft.write(found, target.at.is_empty()).map_err(bad)?;
        }
        store(pool.clone(), me.clone(), &name, value)
            .await
            .map_err(|e| (e.status(), e.to_string()))
    };
    match done.await {
        Ok(()) => Redirect::to(&address(&base, &name)).into_response(),
        Err((status, said)) => editor(base, pool, me, shell, target, loaded, draft, said, status).await,
    }
}
