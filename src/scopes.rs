//! Scopes: named label filters that narrow the Prometheus and Loki queries of a dashboard or of
//! Explore, and the dashboards that belong to them.
//! Dependencies: ui::matcher (how a filter is written). Main functions: router, list, narrowing.
//! Side effects: Changes the scope table.

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    AppState,
    error::Error,
    session::Session,
    ui::{links, matcher},
};

const MOST: i64 = 500;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/scopes", get(all).post(create))
        .route("/api/scopes/{uid}", get(one).put(replace).delete(remove))
}

#[derive(Clone, Default, Deserialize, Serialize, sqlx::FromRow)]
#[serde(default, rename_all = "camelCase")]
pub struct Scope {
    pub uid: String,
    pub title: String,
    pub section: String,
    pub filters: Vec<String>,
    pub dashboards: Vec<String>,
    pub links: Vec<String>,
    pub is_default: bool,
}

impl Scope {
    /// Its name with the heading it stands under.
    pub fn name(&self) -> String {
        match self.section.as_str() {
            "" => self.title.clone(),
            section => format!("{section}: {}", self.title),
        }
    }
}

fn bad(message: &'static str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, message)
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, "Scope not found")
}

pub async fn list(pool: &PgPool, org_id: i64) -> Result<Vec<Scope>, sqlx::Error> {
    sqlx::query_as(
        "SELECT uid, title, section, filters, dashboards, links, is_default FROM scope
         WHERE org_id = $1 ORDER BY lower(section), lower(title), uid",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
}

/// Title and address of a link as typed, `Title | address` or an address alone.
pub fn place(typed: &str, base: &(dyn Fn(&str) -> String + Sync)) -> Option<(String, String)> {
    let (title, address) = typed.rsplit_once('|').unwrap_or((typed, typed));
    links::safe(address, base).map(|address| (title.trim().to_owned(), address))
}

/// The uids of `asked` that exist, or the default scopes if there are none.
pub fn chosen<'a>(scopes: &[Scope], asked: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut known: Vec<String> = asked
        .filter(|uid| scopes.iter().any(|s| s.uid == *uid))
        .map(str::to_owned)
        .collect();
    if known.is_empty() {
        known = scopes.iter().filter(|s| s.is_default).map(|s| s.uid.clone()).collect();
    }
    known
}

/// The matchers of the chosen scopes. Scopes that want different values of one label are joined,
/// since nothing carries both.
pub fn narrowing(scopes: &[Scope], chosen: &[String]) -> Vec<String> {
    let mut equal: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut others = BTreeSet::new();
    let filters = scopes
        .iter()
        .filter(|s| chosen.contains(&s.uid))
        .flat_map(|s| &s.filters);
    for (label, operator, value) in filters.filter_map(|typed| matcher::parse(typed)) {
        match operator {
            "=" => drop(equal.entry(label).or_default().insert(value)),
            _ => drop(others.insert(matcher::written(&label, operator, &value))),
        }
    }
    let equal = equal.into_iter().map(|(label, values)| {
        let mut values = values.into_iter();
        match (values.next(), values.len()) {
            (Some(only), 0) => matcher::written(&label, "=", &only),
            (first, _) => {
                let either: Vec<String> = first.into_iter().chain(values).map(|v| regex::escape(&v)).collect();
                matcher::written(&label, "=~", &either.join("|"))
            }
        }
    });
    equal.chain(others).collect()
}

/// Stores the scope under its uid, a new one if that is empty. Returns the uid.
pub async fn save(pool: &PgPool, me: &Session, mut scope: Scope) -> Result<String, Error> {
    me.require_editor()?;
    let words = |text: &str| text.trim().to_owned();
    (scope.title, scope.section) = (words(&scope.title), words(&scope.section));
    if scope.title.is_empty() || scope.title.chars().count() > 190 || scope.section.chars().count() > 190 {
        return Err(bad("A title is 1 to 190 characters, a heading at most 190"));
    }
    let named = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if scope.uid.len() > 40 || !scope.uid.chars().all(named) {
        return Err(bad("A uid is at most 40 letters, digits, dashes and underscores"));
    }
    for list in [&mut scope.filters, &mut scope.dashboards, &mut scope.links] {
        list.iter_mut().for_each(|item| *item = item.trim().to_owned());
        list.retain(|item| !item.is_empty());
        if list.len() > 200 || list.iter().any(|item| item.len() > 1000) {
            return Err(bad("A scope has at most 200 filters, 200 dashboards and 200 links"));
        }
    }
    if scope.filters.iter().any(|typed| matcher::parse(typed).is_none()) {
        return Err(bad("Write each filter as label=value, with = != =~ or !~"));
    }
    if scope.links.iter().any(|typed| place(typed, &str::to_owned).is_none()) {
        return Err(bad(
            "Write each link as Title | https://address, or a path that starts with /",
        ));
    }
    let saved = sqlx::query_scalar(
        "INSERT INTO scope (org_id, uid, title, section, filters, dashboards, links, is_default)
         SELECT $1, coalesce(nullif($2, ''), replace(gen_random_uuid()::text, '-', '')), $3, $4, $5, $6, $7, $8
         WHERE (SELECT count(*) FROM scope WHERE org_id = $1 AND uid <> $2) < $9
         ON CONFLICT (org_id, uid) DO UPDATE SET title = excluded.title, section = excluded.section,
             filters = excluded.filters, dashboards = excluded.dashboards,
             links = excluded.links, is_default = excluded.is_default, updated_at = now()
         RETURNING uid",
    )
    .bind(me.org_id)
    .bind(&scope.uid)
    .bind(&scope.title)
    .bind(&scope.section)
    .bind(&scope.filters)
    .bind(&scope.dashboards)
    .bind(&scope.links)
    .bind(scope.is_default)
    .bind(MOST)
    .fetch_optional(pool)
    .await?;
    saved.ok_or(bad("An org has at most 500 scopes"))
}

pub async fn delete(pool: &PgPool, me: &Session, uid: &str) -> Result<(), Error> {
    me.require_editor()?;
    let done = sqlx::query("DELETE FROM scope WHERE org_id = $1 AND uid = $2")
        .bind(me.org_id)
        .bind(uid)
        .execute(pool)
        .await?;
    match done.rows_affected() {
        0 => Err(missing()),
        _ => Ok(()),
    }
}

pub async fn find(pool: &PgPool, me: &Session, uid: &str) -> Result<Scope, Error> {
    let all = list(pool, me.org_id).await?;
    all.into_iter().find(|scope| scope.uid == uid).ok_or_else(missing)
}

async fn all(me: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Scope>>, Error> {
    Ok(Json(list(&pool, me.org_id).await?))
}

async fn one(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Scope>, Error> {
    find(&pool, &me, &uid).await.map(Json)
}

async fn create(
    me: Session,
    State(pool): State<PgPool>,
    Json(scope): Json<Scope>,
) -> Result<(StatusCode, Json<Scope>), Error> {
    if !scope.uid.is_empty() && find(&pool, &me, &scope.uid).await.is_ok() {
        return Err(Error::new(StatusCode::CONFLICT, "A scope with this uid exists"));
    }
    let uid = save(&pool, &me, scope).await?;
    Ok((StatusCode::CREATED, Json(find(&pool, &me, &uid).await?)))
}

async fn replace(
    me: Session,
    State(pool): State<PgPool>,
    Path(uid): Path<String>,
    Json(scope): Json<Scope>,
) -> Result<Json<Scope>, Error> {
    find(&pool, &me, &uid).await?;
    let uid = save(&pool, &me, Scope { uid, ..scope }).await?;
    find(&pool, &me, &uid).await.map(Json)
}

async fn remove(me: Session, State(pool): State<PgPool>, Path(uid): Path<String>) -> Result<Json<Value>, Error> {
    delete(&pool, &me, &uid).await?;
    Ok(Json(json!({ "message": "Scope deleted" })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_with_different_values_of_a_label_are_joined() {
        let scope = |uid: &str, filters: &[&str]| Scope {
            uid: uid.into(),
            filters: filters.iter().map(|f| (*f).to_owned()).collect(),
            ..Scope::default()
        };
        let all = [
            scope("a", &["env=prod", "job=~api.*"]),
            scope("b", &["env=dev.1", "job=~api.*"]),
            scope("c", &["env=other"]),
        ];
        let within = |chosen: &[&str]| {
            let chosen: Vec<String> = chosen.iter().map(|c| (*c).to_owned()).collect();
            narrowing(&all, &chosen)
        };
        assert_eq!(within(&["a"]), [r#"env="prod""#, r#"job=~"api.*""#]);
        assert_eq!(within(&["a", "b"]), [r#"env=~"dev\\.1|prod""#, r#"job=~"api.*""#]);
        assert!(within(&["x"]).is_empty());

        assert_eq!(chosen(&all, ["x", "c"].into_iter()), ["c"]);
        assert!(chosen(&all, ["x"].into_iter()).is_empty());
        let mut all = all;
        all[1].is_default = true;
        assert_eq!(chosen(&all, ["x"].into_iter()), ["b"]);
        let place = |typed: &str| place(typed, &|path| format!("/zenith{path}"));
        assert_eq!(place("Home | /d/x"), Some(("Home".into(), "/zenith/d/x".into())));
        assert_eq!(place("Bad | javascript:alert(1)"), None);
    }
}
