//! Panel actions: named requests a panel offers, sent by the server only as the dashboard saved
//! them. Dependencies: data (data source requests, public client), platform (allow list).

use crate::data::egress::Outgoing as _;
use axum::http::{HeaderMap, HeaderName, HeaderValue, header};
use reqwest::{Method, Url};
use serde_json::Value;
use sqlx::PgPool;

use crate::{data, platform, session::Session, sso};

/// One action of `fieldConfig.defaults.actions`.
pub(crate) struct Action {
    pub title: String,
    /// Asked before it runs.
    pub question: Option<String>,
    method: Method,
    url: String,
    body: String,
    headers: Vec<(String, String)>,
    query: Vec<(String, String)>,
    /// The data source whose credentials go with it.
    source: Option<String>,
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn pairs(value: &Value) -> Vec<(String, String)> {
    let list = value.as_array().into_iter().flatten();
    list.map(|pair| (text(&pair[0]), text(&pair[1])))
        .filter(|(name, _)| !name.is_empty())
        .collect()
}

pub(crate) fn defined(panel: &Value) -> impl Iterator<Item = &Value> {
    panel["fieldConfig"]["defaults"]["actions"]
        .as_array()
        .into_iter()
        .flatten()
}

pub(crate) fn read(action: &Value) -> Option<Action> {
    let through = action["type"] == "infinity";
    let request = &action[if through { "infinity" } else { "fetch" }];
    let method = text(&request["method"]).to_ascii_uppercase();
    Some(Action {
        title: Some(text(&action["title"])).filter(|title| !title.is_empty())?,
        question: action["confirmation"]
            .as_str()
            .filter(|q| !q.is_empty())
            .map(Into::into),
        method: Method::from_bytes(if method.is_empty() { b"POST" } else { method.as_bytes() }).ok()?,
        url: text(&request["url"]),
        body: text(&request["body"]),
        headers: pairs(&request["headers"]),
        query: pairs(&request["queryParams"]),
        source: match through {
            true => Some(text(&request["datasourceUid"])),
            false => None,
        },
    })
}

/// Entries are paths separated by commas, one ending in `*` also allows what starts with it.
fn listed(list: &str, path: &str) -> bool {
    list.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| match entry.strip_suffix('*') {
            Some(start) => path.starts_with(start),
            None => entry == path,
        })
}

/// What a dashboard may not choose: who is asking, and where the request comes from.
fn kept(name: &HeaderName) -> bool {
    let text = name.as_str();
    [header::AUTHORIZATION, header::COOKIE, header::HOST, header::ORIGIN].contains(name)
        || text == sso::HEADER
        || text.starts_with("x-forwarded-")
        || text.starts_with("sec-")
}

fn headers(action: &Action) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (name, value) in &action.headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| "A header name is not valid")?;
        if kept(&name) {
            return Err(format!("An action cannot set the {name} header"));
        }
        headers.insert(
            name,
            HeaderValue::from_str(value).map_err(|_| "A header value is not valid")?,
        );
    }
    Ok(headers)
}

/// The address on Zenith itself, normalised so that what is checked is what is sent.
fn own(action: &Action, list: &str, own_address: &str) -> Result<Url, String> {
    let base = Url::parse(&format!("http://{own_address}")).map_err(|error| error.to_string())?;
    let mut url = base.join(&action.url).map_err(|_| "The action has no valid address")?;
    // `/\\host` is another host, and the request carries the person's own sign-in.
    if url.origin() != base.origin() {
        return Err("The action has no valid address".into());
    }
    if !action.query.is_empty() {
        url.query_pairs_mut().extend_pairs(&action.query);
    }
    // Reading is what the person could do by opening the address, changing needs the list.
    if action.method != Method::GET && !listed(list, url.path()) {
        return Err(format!("{} is not in security.actions_allow_post_url", url.path()));
    }
    Ok(url)
}

/// Sends the action for the person and returns the status that answered it.
/// `asking` are the headers of the person's own request, which say who they are.
pub(crate) async fn run(pool: &PgPool, me: &Session, action: &Action, asking: &HeaderMap) -> Result<u16, String> {
    let headers = headers(action)?;
    let body = action.body.clone().into_bytes();
    if let Some(source) = &action.source {
        let mut path = action.url.trim_start_matches('/').to_owned();
        if path.contains("://") || path.contains("..") || path.to_ascii_lowercase().contains("%2e") {
            return Err("An action through a data source takes a plain path below it".into());
        }
        if !action.query.is_empty() {
            let mut url = Url::parse("http://source.invalid").map_err(|error| error.to_string())?;
            url.query_pairs_mut().extend_pairs(&action.query);
            let separator = if path.contains('?') { '&' } else { '?' };
            path = format!("{path}{separator}{}", url.query().unwrap_or_default());
        }
        let status = data::act(pool, me, source, action.method.clone(), &path, &headers, body).await?;
        return Ok(status.as_u16());
    }
    let request = if action.url.starts_with('/') && !action.url.starts_with("//") {
        let list = platform::stored(pool, "security.actions_allow_post_url")
            .await
            .unwrap_or_default();
        let bind = platform::bind_address(|name| std::env::var(name).ok());
        let url = own(
            action,
            &list,
            &bind.replace("0.0.0.0", "127.0.0.1").replace("[::]", "[::1]"),
        )?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|error| error.to_string())?;
        let mut request = client.request(action.method.clone(), url).headers(headers);
        for name in [sso::HEADER, header::AUTHORIZATION.as_str()] {
            if let Some(value) = asking.get(name) {
                request = request.header(name, value);
            }
        }
        request
    } else {
        // Editors choose these addresses, so only the public internet is reached.
        let client = data::http::public_client(&action.url).await?;
        client
            .request(action.method.clone(), &action.url)
            .headers(headers)
            .query(&action.query)
    };
    let response = request
        .body(body)
        .send_cleaned()
        .await
        .map_err(|error| format!("Request failed: {}", error.without_url()))?;
    Ok(response.status().as_u16())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fetch(method: &str, url: &str) -> Action {
        read(&json!({ "title": "a", "type": "fetch", "fetch": { "method": method, "url": url } })).unwrap()
    }

    #[test]
    fn only_listed_paths_of_zenith_are_changed() {
        let try_it = |method: &str, url: &str, list: &str| own(&fetch(method, url), list, "127.0.0.1:3000").is_ok();
        assert!(try_it("GET", "/api/org", ""));
        assert!(!try_it("POST", "/api/org", ""));
        for url in ["/\\\\evil.example/x", "//evil.example/x", "http://evil.example/x"] {
            assert!(!try_it("GET", url, ""), "{url}");
        }
        assert!(try_it("POST", "/api/annotations", "/api/annotations"));
        assert!(try_it("DELETE", "/api/hooks/1", "/api/x, /api/hooks/*"));
        assert!(!try_it("POST", "/api/hooks/../admin", "/api/hooks/*"));
        assert!(!try_it("POST", "/api/hooks/%2e%2e/admin", "/api/hooks/*"));
    }

    #[test]
    fn an_action_cannot_say_who_is_asking() {
        for name in ["Authorization", "Cookie", "Origin", "X-Forwarded-Host", sso::HEADER] {
            let mut action = fetch("POST", "/api/org");
            action.headers = vec![(name.into(), "x".into())];
            assert!(headers(&action).is_err(), "{name}");
        }
    }
}
