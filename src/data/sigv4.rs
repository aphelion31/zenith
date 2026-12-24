//! AWS Signature Version 4 for the HTTP data sources that ask for it, such as Amazon OpenSearch
//! Service and Amazon Managed Service for Prometheus.

use std::pin::Pin;

use chrono::Utc;
use reqwest::{
    Request,
    header::{AUTHORIZATION, HeaderName, HeaderValue},
};
use serde_json::json;
use sha2::{Digest as _, Sha256};

use super::{
    DataSource, Secrets,
    aws_auth::{self, Keys},
    cloud, limits,
};

/// Signs `request` in place if the data source and the server ask for it.
pub(super) async fn sign(source: &DataSource, secrets: &Secrets, request: &mut Request) -> Result<(), String> {
    let data = |name: &str| source.json_data[name].as_str().filter(|v| !v.is_empty());
    let limits = limits();
    if source.json_data["sigV4Auth"] != true {
        return Ok(());
    }
    if !limits.sigv4 {
        return Err("SigV4 is not enabled on this server".into());
    }
    let region = cloud::plain(data("sigV4Region").ok_or("The data source has no SigV4 region")?)?;
    let service = match data("sigV4Service") {
        Some(service) => cloud::plain(service)?,
        None if source.kind == "prometheus" => "aps",
        None => "es",
    };
    let provider = data("sigV4AuthType").unwrap_or("keys");
    let host = request.url().host_str().ok_or("Data source URL has no host")?;
    // The server's own credentials, and the session token with them, only ever go to AWS.
    if provider != "keys" && !(host.ends_with(".amazonaws.com") || host.ends_with(".amazonaws.com.cn")) {
        return Err("Signing in as this server works only with an amazonaws.com URL".into());
    }
    // The same providers and role rules as for CloudWatch. Without a URL, STS is asked at AWS.
    let signer = DataSource {
        url: String::new(),
        json_data: json!({
            "authType": provider,
            "profile": data("sigV4Profile"),
            "assumeRoleArn": data("sigV4AssumeRoleArn"),
            "externalId": data("sigV4ExternalId"),
            // Asking for a role takes the same way out as the data.
            "enableSecureSocksProxy": source.json_data["enableSecureSocksProxy"],
            "secureSocksProxyUsername": source.json_data["secureSocksProxyUsername"],
        }),
        ..source.clone()
    };
    let stored: Secrets = [("accessKey", "sigV4AccessKey"), ("secretKey", "sigV4SecretKey")]
        .into_iter()
        .filter_map(|(as_name, name)| Some((as_name.to_owned(), secrets.get(name)?.clone())))
        .collect();
    // Boxed: assuming a role is itself a request of a data source, which comes back here.
    let asked: Pin<Box<dyn Future<Output = Result<Keys, String>> + Send + '_>> =
        Box::pin(aws_auth::keys(&signer, &stored, region));
    let keys = asked.await?;

    let url = request.url_mut();
    let mut pairs: Vec<String> = url
        .query_pairs()
        .map(|(name, value)| format!("{}={}", encode(&name, false), encode(&value, false)))
        .collect();
    pairs.sort();
    let query = pairs.join("&");
    // Sent exactly as signed: AWS does not read `+` as a space.
    url.set_query((!query.is_empty()).then_some(&query));
    let host = match (url.host_str().unwrap_or_default(), url.port()) {
        (host, Some(port)) => format!("{host}:{port}"),
        (host, None) => host.to_owned(),
    };
    // Every service but S3 signs the path encoded once more.
    let path = encode(url.path(), true);

    let body = request.body().and_then(|body| body.as_bytes()).unwrap_or_default();
    let digest = hex::encode(Sha256::digest(body));
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut headers = vec![
        ("host", host.as_str()),
        ("x-amz-content-sha256", &digest),
        ("x-amz-date", &stamp),
    ];
    if let Some(token) = &keys.token {
        headers.push(("x-amz-security-token", token));
    }
    let signed = cloud::sigv4(
        (&keys.id, &keys.secret),
        (region, service),
        &stamp,
        (request.method().as_str(), &path, &query),
        &headers,
        body,
    );
    if limits.sigv4_log {
        // Names and places only: the headers may carry a session token.
        tracing::info!(source = %source.uid, region, service, method = %request.method(), path, "SigV4 signed");
    }
    let mut found = Vec::new();
    for (name, value) in headers.into_iter().filter(|h| h.0 != "host") {
        let value = HeaderValue::from_str(value).map_err(|_| "An AWS credential is not valid")?;
        found.push((HeaderName::from_static(name), value));
    }
    let signed = HeaderValue::from_str(&signed).map_err(|_| "An AWS credential is not valid")?;
    found.push((AUTHORIZATION, signed));
    // `insert` replaces whatever basic authentication put there.
    for (name, value) in found {
        request.headers_mut().insert(name, value);
    }
    Ok(())
}

/// Percent encoding as AWS wants it.
fn encode(text: &str, keep_slash: bool) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => char::from(byte).to_string(),
            b'/' if keep_slash => "/".to_owned(),
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn encodes_as_aws_wants_it() {
        assert_eq!(super::encode("/logs-%2A/_search", true), "/logs-%252A/_search");
        assert_eq!(super::encode("a b&c/d", false), "a%20b%26c%2Fd");
    }
}
