//! What the operator keeps from leaving the server: hosts that are never asked
//! (`security.egress.host_deny_list`), and headers and cookies taken off every request
//! (`header_drop_list`, `cookie_drop_list`).

use reqwest::{Request, RequestBuilder, Response, header::COOKIE, header::HeaderValue};

use super::limits;

/// Names are written apart by commas or spaces and compared without case.
fn listed(list: &str) -> impl Iterator<Item = &str> {
    list.split([',', ' ']).filter(|name| !name.is_empty())
}

pub(super) fn denied(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    listed(&limits().deny_hosts).any(|name| name.trim_end_matches('.').eq_ignore_ascii_case(host))
}

/// Takes the listed headers and cookies off, and points a request for a denied host nowhere.
pub(super) fn clean(request: &mut Request) {
    let limits = limits();
    if request.url().host_str().is_some_and(denied) {
        // `.invalid` never resolves. Connections made for a host check it earlier, with a message.
        let _ = request.url_mut().set_host(Some("blocked.invalid"));
    }
    let headers = request.headers_mut();
    for name in listed(&limits.drop_headers) {
        headers.remove(name.to_ascii_lowercase().as_str());
    }
    if limits.drop_cookies.is_empty() {
        return;
    }
    let kept: Vec<String> = headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or_default().trim();
            !pair.is_empty() && !listed(&limits.drop_cookies).any(|dropped| dropped == name)
        })
        .map(str::to_owned)
        .collect();
    headers.remove(COOKIE);
    if let Ok(value) = HeaderValue::from_str(&kept.join("; "))
        && !kept.is_empty()
    {
        headers.insert(COOKIE, value);
    }
}

/// `send` for every request that does not leave through `http::dispatch`.
pub(crate) trait Outgoing {
    async fn send_cleaned(self) -> reqwest::Result<Response>;
}

impl Outgoing for RequestBuilder {
    async fn send_cleaned(self) -> reqwest::Result<Response> {
        let (client, request) = self.build_split();
        let mut request = request?;
        clean(&mut request);
        client.execute(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::{super::TEST_LIMITS, *};

    #[tokio::test]
    async fn listed_headers_cookies_and_hosts_do_not_leave() {
        let limits = super::super::Limits {
            deny_hosts: "Internal.Example, 10.0.0.9".into(),
            drop_headers: "X-Secret".into(),
            drop_cookies: "session".into(),
            ..Default::default()
        };
        TEST_LIMITS
            .scope(limits, async {
                let build = |url: &str| {
                    let mut request = reqwest::Client::new()
                        .get(url)
                        .header("x-secret", "1")
                        .header("cookie", "session=abc; theme=dark")
                        .build()
                        .unwrap();
                    clean(&mut request);
                    request
                };
                let kept = build("http://fine.example/a");
                assert!(!kept.headers().contains_key("x-secret"));
                assert_eq!(kept.headers()[COOKIE], "theme=dark");
                assert_eq!(kept.url().host_str(), Some("fine.example"));
                assert_eq!(
                    build("http://internal.example./a").url().host_str(),
                    Some("blocked.invalid")
                );
                assert!(denied("10.0.0.9") && !denied("10.0.0.90"));
            })
            .await;
    }
}
