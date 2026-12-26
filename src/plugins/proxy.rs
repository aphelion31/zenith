//! The `routes` of a `plugin.json`: a request the server sends on for a plugin, adding the secrets
//! the plugin's frontend never sees.
//! Dependencies: catalog, data (egress, limits). Main functions: app, through.
//! Side effects: requests to the hosts the routes name.

use std::sync::Arc;

use axum::{
    Extension,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::Policy;
use crate::{
    data::{Key, Secrets, egress::Outgoing as _},
    error::Error,
    session::Session,
};

/// What the templates of a route may read.
pub(crate) struct Values {
    pub url: String,
    pub json: Value,
    pub secrets: Secrets,
}

fn refused(status: StatusCode, why: &str) -> Error {
    Error::owned(status, why.to_owned())
}

/// Fills `{{ .JsonData.x }}`, `{{ .SecureJsonData.x }}` and `{{ .URL }}`. Anything else is refused
/// rather than sent as it is.
fn filled(text: &str, values: &Values) -> Result<String, Error> {
    let unsupported = || {
        refused(
            StatusCode::BAD_GATEWAY,
            "The route uses a template Zenith does not know",
        )
    };
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("{{") {
        let (name, after) = after.split_once("}}").ok_or_else(unsupported)?;
        let name = name.trim();
        out.push_str(before);
        if name == ".URL" {
            out.push_str(&values.url);
        } else if let Some(key) = name.strip_prefix(".JsonData.") {
            match &values.json[key] {
                Value::String(text) => out.push_str(text),
                Value::Null => {}
                other => out.push_str(&other.to_string()),
            }
        } else if let Some(key) = name.strip_prefix(".SecureJsonData.") {
            out.push_str(values.secrets.get(key).map_or("", String::as_str));
        } else {
            return Err(unsupported());
        }
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

/// The path as the other side reads it, and for each of its bytes where the next one starts in
/// the encoded path.
fn decoded(raw: &str) -> (Vec<u8>, Vec<usize>) {
    let bytes = raw.as_bytes();
    let (mut out, mut ends, mut at) = (Vec::new(), Vec::new(), 0);
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .filter(|_| bytes[at] == b'%')
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(hex.unwrap_or(bytes[at]));
        at += if hex.is_some() { 3 } else { 1 };
        ends.push(at);
    }
    (out, ends)
}

/// The first route for this method whose path is the request's, or a folder above it, and what of
/// the request's path is left, encoded as it came. Routes are chosen by the decoded path, as the
/// other side reads it, so no spelling gets past the route that guards a folder.
pub(crate) fn matching<'a, 'b>(
    routes: &'a Value,
    method: &Method,
    raw: &'b str,
) -> Result<Option<(&'a Value, &'b str)>, Error> {
    let Some(routes) = routes.as_array().filter(|routes| !routes.is_empty()) else {
        return Ok(None);
    };
    let (path, ends) = decoded(raw);
    // Some servers merge `//` or read `\\` as `/`, which would turn one folder into another after
    // it was checked.
    if path.starts_with(b"/") || path.contains(&b'\\') || path.windows(2).any(|two| two == b"//") {
        return Err(refused(StatusCode::BAD_REQUEST, "The path has an empty segment"));
    }
    Ok(routes.iter().find_map(|route| {
        let wanted = route["method"].as_str().unwrap_or("*");
        if !matches!(wanted, "" | "*") && !wanted.eq_ignore_ascii_case(method.as_str()) {
            return None;
        }
        let prefix = route["path"].as_str().unwrap_or_default().trim_matches('/');
        if prefix.is_empty() {
            return Some((route, raw));
        }
        let after = path.strip_prefix(prefix.as_bytes())?;
        if !after.is_empty() && after[0] != b'/' {
            return None;
        }
        // Past the prefix, and past the slash after it however it is written.
        let used = prefix.len() + usize::from(!after.is_empty());
        Some((route, &raw[ends[used - 1]..]))
    }))
}

/// `reqRole` and `reqAction` of the route.
pub(crate) fn permit(route: &Value, org_role: &str, held: &dyn Fn(&str) -> bool) -> Result<(), Error> {
    let allowed = match route["reqRole"].as_str().unwrap_or_default() {
        "" | "Viewer" => true,
        "Editor" => matches!(org_role, "Editor" | "Admin"),
        _ => org_role == "Admin",
    };
    let action = route["reqAction"].as_str().unwrap_or_default();
    match allowed && (action.is_empty() || held(action)) {
        true => Ok(()),
        false => Err(refused(
            StatusCode::FORBIDDEN,
            "You may not use this route of the plugin",
        )),
    }
}

/// Sends one request where the route says. Nothing of the caller's goes along but the method, the
/// body and what describes it.
pub(crate) async fn through(
    route: &Value,
    rest: &str,
    query: Option<&str>,
    values: &Values,
    method: Method,
    asked: &HeaderMap,
    body: Bytes,
) -> Result<Response, Error> {
    let bad = |why: &str| refused(StatusCode::BAD_GATEWAY, why);
    if ["tokenAuth", "jwtTokenAuth", "body"]
        .iter()
        .any(|key| !route[*key].is_null())
    {
        return Err(bad(
            "The route needs token or body handling, which Zenith does not have",
        ));
    }
    let base = filled(route["url"].as_str().unwrap_or_default(), values)?;
    let base = base.trim_end_matches('/');
    let target = match rest {
        "" => base.to_owned(),
        rest => format!("{base}/{rest}"),
    };
    let mut url = reqwest::Url::parse(&target).map_err(|_| bad("The route has no usable URL"))?;
    crate::data::http::check_url(url.as_str()).map_err(bad)?;
    crate::data::http::allowed(url.clone()).map_err(|why| refused(StatusCode::BAD_GATEWAY, &why))?;
    url.set_query(query);
    let listed = |key: &str| -> Result<Vec<(String, String)>, Error> {
        let items = route[key].as_array().into_iter().flatten();
        items
            .map(|item| {
                let name = item["name"].as_str().unwrap_or_default().to_owned();
                Ok((name, filled(item["content"].as_str().unwrap_or_default(), values)?))
            })
            .collect()
    };
    for (name, content) in listed("urlParams")? {
        url.query_pairs_mut().append_pair(&name, &content);
    }
    let limits = crate::data::limits();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(limits.timeout)
        .build()
        .map_err(|_| bad("No client could be made"))?;
    let mut request = client.request(method, url);
    for name in [header::CONTENT_TYPE, header::ACCEPT] {
        if let Some(value) = asked.get(&name) {
            request = request.header(name, value.clone());
        }
    }
    let mut headers = HeaderMap::new();
    for (name, content) in listed("headers")? {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| bad("The route has a header without a name"))?;
        let value = HeaderValue::from_str(&content).map_err(|_| bad("A header of the route cannot be sent"))?;
        headers.insert(name, value);
    }
    // The error names the URL, which may hold a secret.
    let failed = |error: reqwest::Error| bad(&format!("Request failed: {}", error.without_url()));
    let answer = request
        .headers(headers)
        .body(body)
        .send_cleaned()
        .await
        .map_err(failed)?;
    let status = match answer.status() {
        // Would read as "your session ended".
        StatusCode::UNAUTHORIZED => StatusCode::BAD_REQUEST,
        status if status.is_redirection() => StatusCode::BAD_GATEWAY,
        status => status,
    };
    let kind = answer.headers().get(header::CONTENT_TYPE).cloned();
    let content = crate::data::http::read(answer).await.map_err(|why| bad(&why))?;
    let mut response = (status, content).into_response();
    let out = response.headers_mut();
    match kind {
        Some(kind) => out.insert(header::CONTENT_TYPE, kind),
        None => out.remove(header::CONTENT_TYPE),
    };
    out.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    out.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(response)
}

/// The routes of an installed plugin, when it may be used at all.
pub(crate) async fn routes_of(pool: &PgPool, policy: &Policy, id: &str) -> Result<Option<Value>, Error> {
    if !policy.enabled {
        return Ok(None);
    }
    let found: Option<(Value, String)> = sqlx::query_as("SELECT meta, signature FROM plugin WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(found
        .filter(|(_, signature)| policy.allows(id, signature))
        .map(|(meta, _)| meta["routes"].clone()))
}

/// `/api/plugin-proxy/{id}/…` of an app the org turned on.
#[allow(clippy::too_many_arguments)] // one extractor per part of the request
pub(super) async fn app(
    me: Session,
    State(pool): State<PgPool>,
    Extension(policy): Extension<Arc<Policy>>,
    Extension(key): Extension<Key>,
    Path((id, _)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Error> {
    let missing = || refused(StatusCode::NOT_FOUND, "Plugin route not found");
    let routes = routes_of(&pool, &policy, &id).await?.ok_or_else(missing)?;
    let (enabled, json_data, secrets) = super::catalog::stored(&pool, me.org_id, &id, &key).await?;
    if !enabled {
        return Err(missing());
    }
    // The path as it was sent, so its encoding reaches the other side unchanged.
    let path = uri.path().splitn(5, '/').nth(4).unwrap_or_default();
    if crate::data::escapes(path) {
        return Err(refused(StatusCode::BAD_REQUEST, "The path must stay below the route"));
    }
    let held = crate::boot::actions(&pool, &me).await?;
    let (route, rest) = matching(&routes, &method, path)?.ok_or_else(missing)?;
    if !held.contains_key("plugins.app:access") {
        return Err(refused(StatusCode::FORBIDDEN, "You may not use apps"));
    }
    permit(route, &me.org_role, &|action| held.contains_key(action))?;
    let values = Values {
        url: String::new(),
        json: json_data,
        secrets,
    };
    through(route, rest, uri.query(), &values, method, &headers, body).await
}

/// The settings a test or a data source route reads.
pub(crate) fn values(url: String, json_data: Value, secrets: Secrets) -> Values {
    Values {
        url,
        json: if json_data.is_null() { json!({}) } else { json_data },
        secrets,
    }
}
