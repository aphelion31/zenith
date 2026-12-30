//! What the panels that list things share: the viewer they read as and the page they sit on.
//! Dependencies: askama, session. Main: `Listing`. Side effects: None.

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::PgPool;

use crate::{data::query::Range, error::Error, session::Session};

pub struct Listing<'a> {
    pub pool: &'a PgPool,
    /// Who looks: everything listed is read with their permissions.
    pub me: Session,
    pub id: &'a str,
    pub title: &'a str,
    /// The panel JSON. `__page` holds what the dashboard page knows: base path, uid and address.
    pub panel: &'a Value,
    /// Milliseconds.
    pub range: Range,
}

impl Listing<'_> {
    pub fn option(&self, name: &str) -> &Value {
        &self.panel["options"][name]
    }

    pub fn flag(&self, name: &str, default: bool) -> bool {
        self.option(name).as_bool().unwrap_or(default)
    }

    pub fn text(&self, name: &str) -> &str {
        self.option(name).as_str().unwrap_or_default()
    }

    /// A configured number of rows, never above `max`.
    pub fn count(&self, name: &str, default: usize, max: usize) -> usize {
        let wanted = self.option(name).as_u64().filter(|n| *n > 0);
        wanted.map_or(default, |n| (n as usize).min(max))
    }

    pub fn page(&self, name: &str) -> &str {
        self.panel["__page"][name].as_str().unwrap_or_default()
    }

    /// An address inside Zenith, below the path it is served under.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.page("base"))
    }
}

pub fn render(template: &impl askama::Template) -> Result<String, Error> {
    template.render().map_err(|error| {
        tracing::error!(%error, "template error");
        Error::new(StatusCode::INTERNAL_SERVER_ERROR, "Could not draw this panel")
    })
}

#[cfg(test)]
pub(super) mod tests {
    use serde_json::{Value, json};
    use sqlx::PgPool;

    use crate::{tests::call, ui::dashboards::tests::send};

    /// The page of a dashboard holding one panel, as the role sees it.
    pub async fn page_with(pool: &PgPool, role: &str, kind: &str, options: Value) -> String {
        let panel = json!({ "id": 1, "type": kind, "title": "List", "gridPos": { "x": 0, "y": 0, "w": 12, "h": 8 },
                            "options": options });
        let board = json!({ "dashboard": { "uid": "host", "title": "Host", "panels": [panel] }, "overwrite": true });
        let (status, out) = call(pool, "POST", "/api/dashboards/db", Some("superadmin"), Some(board)).await;
        assert_eq!(status, 200, "{out}");
        let (status, _, html) = send(pool, role, "/d/host?from=now-1h&to=now&var-env=prod", None).await;
        assert_eq!(status, 200, "{html}");
        assert!(!html.contains("cannot draw") && !html.contains("style="), "{html}");
        html
    }
}
