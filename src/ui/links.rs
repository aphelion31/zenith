//! Links a dashboard or a panel carries: to other dashboards and to other sites.
//! Dependencies: serde_json.
//! Main functions: link, list. Side effects: None.

use serde_json::Value;

pub struct Link {
    pub title: String,
    pub url: String,
    pub new_tab: bool,
    pub tip: String,
}

/// What a link may carry along from the page it sits on.
pub struct Here<'a> {
    /// Turns a path of this server into an address.
    pub base: &'a (dyn Fn(&str) -> String + Sync),
    /// `from=..&to=..`, encoded.
    pub time: &'a str,
    /// `var-name=..` pairs, encoded and joined by `&`.
    pub vars: &'a str,
}

/// A path of this server, or a web or mail address. Anything that could run script, or that a
/// browser would read as another host than it seems, is refused.
pub fn safe(url: &str, base: &(dyn Fn(&str) -> String + Sync)) -> Option<String> {
    let url = url.trim();
    if url.chars().any(|c| c.is_control() || c == '\\') {
        return None;
    }
    if url.starts_with('/') {
        return (!url.starts_with("//")).then(|| base(url));
    }
    let lower = url.to_ascii_lowercase();
    ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
        .then(|| url.to_owned())
}

pub fn link(item: &Value, here: &Here) -> Option<Link> {
    let mut url = safe(item["url"].as_str()?, here.base)?;
    let fragment = url.find('#').map(|at| url.split_off(at)).unwrap_or_default();
    for (wanted, query) in [("keepTime", here.time), ("includeVars", here.vars)] {
        if item[wanted] == true && !query.is_empty() {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(query);
        }
    }
    url.push_str(&fragment);
    let title = item["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Link");
    Some(Link {
        title: title.to_owned(),
        url,
        new_tab: item["targetBlank"] == true,
        tip: item["tooltip"].as_str().unwrap_or_default().to_owned(),
    })
}

pub fn list(items: &Value, here: &Here) -> Vec<Link> {
    let items = items.as_array().into_iter().flatten();
    items.filter_map(|item| link(item, here)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_plain_addresses_become_links_and_they_carry_what_was_asked() {
        let base = |path: &str| format!("/z{path}");
        let here = Here {
            base: &base,
            time: "from=now-1h&to=now",
            vars: "var-host=db",
        };
        for bad in [
            "javascript:alert(1)",
            " JavaScript:alert(1)",
            "data:text/html,x",
            "//evil.test",
            "/\\evil.test",
            "/\t/evil.test",
            "evil.test",
            "",
        ] {
            assert!(link(&json!({ "url": bad }), &here).is_none(), "{bad}");
        }
        let item = json!({ "url": "/d/a?x=1#top", "title": "A", "keepTime": true, "includeVars": true });
        let found = link(&item, &here).unwrap();
        assert_eq!(found.url, "/z/d/a?x=1&from=now-1h&to=now&var-host=db#top");
        let found = link(&json!({ "url": "https://example.com/", "targetBlank": true }), &here).unwrap();
        assert!(found.new_tab && found.url == "https://example.com/" && found.title == "Link");
    }
}
