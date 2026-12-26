//! Where the AWS credentials of a data source come from.
//!
//! `keys` are the ones stored on the data source. Every other provider signs in as this server, so
//! the operator has to allow it, and such a data source cannot name its own URL: the credentials
//! would follow it.
// ponytail: credentials are fetched for every query, cache them if STS ever throttles.

use super::egress::Outgoing as _;
use std::time::Duration;

use reqwest::{Client, redirect::Policy};
use serde_json::Value;

use super::{DataSource, Secrets, cloud, limits};

#[derive(Debug, PartialEq)]
pub struct Keys {
    pub id: String,
    pub secret: String,
    pub token: Option<String>,
}

pub async fn keys(source: &DataSource, secrets: &Secrets, region: &str) -> Result<Keys, String> {
    let data = |name: &str| source.json_data[name].as_str().filter(|v| !v.is_empty());
    let provider = data("authType").unwrap_or("keys");
    let limits = limits();
    if !limits.aws_providers.split(',').any(|p| p.trim() == provider) {
        return Err(format!("Signing in with '{provider}' is not allowed on this server"));
    }
    if provider != "keys" && !source.url.is_empty() {
        return Err("A data source that signs in as this server cannot have its own URL".into());
    }
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let own = match provider {
        "keys" => {
            let secret = |name: &str| {
                secrets
                    .get(name)
                    .cloned()
                    .ok_or(format!("The data source has no {name}"))
            };
            Keys {
                id: secret("accessKey")?,
                secret: secret("secretKey")?,
                token: secrets.get("sessionToken").cloned(),
            }
        }
        "credentials" => profile(&env, data("profile"))?,
        "ec2_iam_role" => instance(&env).await?,
        _ => default_chain(&env).await?,
    };
    let Some(role) = data("assumeRoleArn") else {
        return Ok(own);
    };
    if !limits.aws_assume_role {
        return Err("Assuming a role is disabled on this server".into());
    }
    let mut form = vec![
        ("Action", "AssumeRole".to_owned()),
        ("Version", "2011-06-15".to_owned()),
        ("RoleArn", role.to_owned()),
        ("RoleSessionName", "zenith".to_owned()),
        ("DurationSeconds", limits.aws_session_seconds.to_string()),
    ];
    // The server's own external id cannot be replaced by the data source.
    let external = match limits.aws_external_id.as_str() {
        "" => data("externalId"),
        fixed => Some(fixed),
    };
    if let Some(external) = external {
        form.push(("ExternalId", external.to_owned()));
    }
    let body = reqwest::Url::parse_with_params("http://form/", &form)
        .map_err(|error| error.to_string())?
        .query()
        .unwrap_or_default()
        .to_owned();
    let kind = ("application/x-www-form-urlencoded", "application/json");
    let answer = cloud::signed_post(source, &own, (region, "sts"), kind, None, body).await?;
    temporary(
        &answer["AssumeRoleResponse"]["AssumeRoleResult"]["Credentials"],
        "SessionToken",
    )
}

fn temporary(credentials: &Value, token: &str) -> Result<Keys, String> {
    let text = |name: &str| credentials[name].as_str().map(str::to_owned);
    match (text("AccessKeyId"), text("SecretAccessKey"), text(token)) {
        (Some(id), Some(secret), token) => Ok(Keys { id, secret, token }),
        _ => Err("AWS gave no credentials".into()),
    }
}

/// A profile of the shared credentials file.
fn profile(env: &impl Fn(&str) -> Option<String>, name: Option<&str>) -> Result<Keys, String> {
    let path = env("AWS_SHARED_CREDENTIALS_FILE")
        .or_else(|| Some(format!("{}/.aws/credentials", env("HOME")?)))
        .ok_or("There is no credentials file")?;
    let text = std::fs::read_to_string(path).map_err(|_| "The credentials file cannot be read")?;
    let name = name.map(str::to_owned).or_else(|| env("AWS_PROFILE"));
    let wanted = format!("[{}]", name.as_deref().unwrap_or("default"));
    let lines = text.lines().map(str::trim);
    let section: Vec<(&str, &str)> = lines
        .skip_while(|line| *line != wanted)
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect();
    let get = |key: &str| section.iter().find(|e| e.0 == key).map(|e| e.1.to_owned());
    match (get("aws_access_key_id"), get("aws_secret_access_key")) {
        (Some(id), Some(secret)) => Ok(Keys {
            id,
            secret,
            token: get("aws_session_token"),
        }),
        _ => Err(format!("The credentials file has no keys under {wanted}")),
    }
}

/// Environment variables, the credentials file, a web identity, the container and the instance.
async fn default_chain(env: &impl Fn(&str) -> Option<String>) -> Result<Keys, String> {
    if let (Some(id), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        let token = env("AWS_SESSION_TOKEN");
        return Ok(Keys { id, secret, token });
    }
    if let Ok(keys) = profile(env, None) {
        return Ok(keys);
    }
    if let (Some(file), Some(role)) = (env("AWS_WEB_IDENTITY_TOKEN_FILE"), env("AWS_ROLE_ARN")) {
        return web_identity(env, &file, &role).await;
    }
    let relative = env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").map(|path| format!("http://169.254.170.2{path}"));
    if let Some(url) = relative.or_else(|| env("AWS_CONTAINER_CREDENTIALS_FULL_URI")) {
        let mut request = local()?.get(url);
        let token = env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE")
            .and_then(|file| std::fs::read_to_string(file).ok())
            .or_else(|| env("AWS_CONTAINER_AUTHORIZATION_TOKEN"));
        if let Some(token) = token {
            request = request.header("authorization", token.trim());
        }
        return temporary(&answer(request).await?, "Token");
    }
    instance(env).await
}

/// A Kubernetes service account token traded for a role.
async fn web_identity(env: &impl Fn(&str) -> Option<String>, file: &str, role: &str) -> Result<Keys, String> {
    let token = std::fs::read_to_string(file).map_err(|_| "The web identity token cannot be read")?;
    let url = env("AWS_ENDPOINT_URL_STS").unwrap_or_else(|| "https://sts.amazonaws.com".into());
    let form = [
        ("Action", "AssumeRoleWithWebIdentity"),
        ("Version", "2011-06-15"),
        ("RoleArn", role),
        ("RoleSessionName", "zenith"),
        ("WebIdentityToken", token.trim()),
    ];
    let request = local()?.post(url).header("accept", "application/json").form(&form);
    let data = answer(request).await?;
    let result = &data["AssumeRoleWithWebIdentityResponse"]["AssumeRoleWithWebIdentityResult"];
    temporary(&result["Credentials"], "SessionToken")
}

/// The role of the machine, from the instance metadata service (version 2).
async fn instance(env: &impl Fn(&str) -> Option<String>) -> Result<Keys, String> {
    let base = env("AWS_EC2_METADATA_SERVICE_ENDPOINT").unwrap_or_else(|| "http://169.254.169.254".into());
    let base = base.trim_end_matches('/');
    let client = local()?;
    let text = async |request: reqwest::RequestBuilder| {
        let response = request
            .send_cleaned()
            .await
            .and_then(reqwest::Response::error_for_status);
        let response = response.map_err(|_| "This machine has no AWS credentials".to_owned())?;
        response
            .text()
            .await
            .map_err(|_| "This machine has no AWS credentials".to_owned())
    };
    let token = client
        .put(format!("{base}/latest/api/token"))
        .header("x-aws-ec2-metadata-token-ttl-seconds", "60");
    let token = text(token).await?;
    let roles = format!("{base}/latest/meta-data/iam/security-credentials/");
    let role = text(client.get(&roles).header("x-aws-ec2-metadata-token", &token)).await?;
    let role = role.lines().next().ok_or("This machine has no role")?;
    let request = client
        .get(format!("{roles}{role}"))
        .header("x-aws-ec2-metadata-token", &token);
    temporary(&answer(request).await?, "Token")
}

/// For the addresses the operator's environment names, which the guard for data sources blocks.
pub(super) fn local() -> Result<Client, String> {
    Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(Policy::none())
        .no_proxy()
        .build()
        .map_err(|error| error.to_string())
}

pub(super) async fn answer(request: reqwest::RequestBuilder) -> Result<Value, String> {
    let failed = |_| "AWS gave no credentials".to_owned();
    let response = request.send_cleaned().await.map_err(failed)?;
    let response = response.error_for_status().map_err(failed)?;
    response.json().await.map_err(failed)
}

#[cfg(test)]
mod tests {
    use axum::{Router, http::Uri};
    use serde_json::json;

    use super::*;

    async fn serve() -> String {
        let app = Router::new().fallback(|uri: Uri| async move {
            let keys =
                |id: &str| json!({ "AccessKeyId": id, "SecretAccessKey": "s", "Token": "t", "SessionToken": "t" });
            match uri.path() {
                "/latest/api/token" => "token".to_owned(),
                "/latest/meta-data/iam/security-credentials/" => "role".to_owned(),
                "/latest/meta-data/iam/security-credentials/role" => keys("machine").to_string(),
                "/container" => keys("container").to_string(),
                _ => json!({ "AssumeRoleWithWebIdentityResponse": { "AssumeRoleWithWebIdentityResult": {
                    "Credentials": keys("web") } } })
                .to_string(),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn the_default_chain_tries_each_place_in_turn() {
        let url = serve().await;
        let dir = std::env::temp_dir().join(format!("zenith-aws-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("credentials");
        std::fs::write(
            &file,
            "[default]\naws_access_key_id = filed\naws_secret_access_key=s\n[two]\n",
        )
        .unwrap();
        let file = file.to_str().unwrap().to_owned();
        let id = async |set: &[(&str, &str)]| {
            let env = |name: &str| set.iter().find(|e| e.0 == name).map(|e| e.1.to_owned());
            default_chain(&env).await.map(|keys| keys.id)
        };
        let variables = [("AWS_ACCESS_KEY_ID", "env"), ("AWS_SECRET_ACCESS_KEY", "s")];
        assert_eq!(id(&variables).await.unwrap(), "env");
        assert_eq!(id(&[("AWS_SHARED_CREDENTIALS_FILE", &file)]).await.unwrap(), "filed");
        let web = [
            ("AWS_WEB_IDENTITY_TOKEN_FILE", file.as_str()),
            ("AWS_ROLE_ARN", "arn"),
            ("AWS_ENDPOINT_URL_STS", url.as_str()),
        ];
        assert_eq!(id(&web).await.unwrap(), "web");
        let container = format!("{url}/container");
        assert_eq!(
            id(&[("AWS_CONTAINER_CREDENTIALS_FULL_URI", &container)]).await.unwrap(),
            "container"
        );
        assert_eq!(
            id(&[("AWS_EC2_METADATA_SERVICE_ENDPOINT", &url)]).await.unwrap(),
            "machine"
        );
        let none = |_: &str| None;
        assert!(profile(&none, None).is_err());
    }
}
