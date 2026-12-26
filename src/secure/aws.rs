//! AWS Secrets Manager as a keeper: its JSON protocol over HTTPS, signed with Signature Version 4,
//! optionally as an assumed role.
//! Dependencies: data (guarded HTTP client, the AWS signature).
//! Main functions: read, write, erase, test. Side effects: calls AWS.

use crate::data::egress::Outgoing as _;
use chrono::Utc;
use serde_json::{Value, json};

use super::{bad, keepers::unanswered};
use crate::{
    data::{aws_signature, http},
    error::Error,
};

#[derive(sqlx::FromRow, Default)]
pub(super) struct Aws {
    /// Another endpoint than AWS's own, such as a VPC endpoint.
    pub url: String,
    pub region: String,
    pub role_arn: String,
    pub external_id: String,
    pub kms_key_id: String,
    #[sqlx(skip)]
    pub access_key: String,
    #[sqlx(skip)]
    pub secret_key: String,
}

struct Keys<'a> {
    id: &'a str,
    secret: &'a str,
    session: Option<&'a str>,
}

/// What AWS answers, or the name of its error.
type Answer = Result<Value, String>;

impl Aws {
    async fn post(
        &self,
        keys: &Keys<'_>,
        service: &str,
        content: &str,
        target: Option<&str>,
        body: String,
    ) -> Result<Answer, Error> {
        let suffix = if self.region.starts_with("cn-") { ".cn" } else { "" };
        let base = match self.url.as_str() {
            "" => format!("https://{service}.{}.amazonaws.com{suffix}", self.region),
            url => url.to_owned(),
        };
        let url = reqwest::Url::parse(&base).map_err(|_| bad("The endpoint is not an address"))?;
        let host = match (url.host_str().unwrap_or_default(), url.port()) {
            (host, Some(port)) => format!("{host}:{port}"),
            (host, None) => host.to_owned(),
        };
        let path = format!("{}/", url.path().trim_end_matches('/'));
        let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        // Signed in this order, which is the alphabetical one.
        let mut headers = vec![("content-type", content), ("host", &host), ("x-amz-date", &stamp)];
        if let Some(session) = keys.session {
            headers.push(("x-amz-security-token", session));
        }
        if let Some(target) = target {
            headers.push(("x-amz-target", target));
        }
        let signed = aws_signature(
            (keys.id, keys.secret),
            (&self.region, service),
            &stamp,
            ("POST", &path, ""),
            &headers,
            body.as_bytes(),
        );
        let address = format!("{}/", base.trim_end_matches('/'));
        let client = http::guarded_client(&address).await.map_err(|problem| {
            tracing::warn!(%problem, "reaching AWS");
            unanswered()
        })?;
        let mut request = client
            .post(&address)
            .header("accept", "application/json")
            .header("authorization", signed);
        for (name, value) in headers.into_iter().filter(|h| h.0 != "host") {
            request = request.header(name, value);
        }
        let response = request.body(body).send_cleaned().await.map_err(|_| unanswered())?;
        let ok = response.status().is_success();
        let answer: Value = response.json().await.map_err(|_| unanswered())?;
        if ok {
            return Ok(Ok(answer));
        }
        let kind = answer["__type"].as_str().unwrap_or_default();
        tracing::warn!(kind, "AWS refused");
        Ok(Err(kind.rsplit('#').next().unwrap_or_default().to_owned()))
    }

    /// The temporary keys of the role, when one is named.
    async fn role(&self) -> Result<Option<(String, String, String)>, Error> {
        if self.role_arn.is_empty() {
            return Ok(None);
        }
        let mut form = vec![
            ("Action", "AssumeRole"),
            ("Version", "2011-06-15"),
            ("RoleArn", self.role_arn.as_str()),
            ("RoleSessionName", "zenith"),
        ];
        if !self.external_id.is_empty() {
            form.push(("ExternalId", self.external_id.as_str()));
        }
        let body = reqwest::Url::parse_with_params("http://form/", &form)
            .ok()
            .and_then(|url| url.query().map(str::to_owned))
            .unwrap_or_default();
        let own = Keys {
            id: &self.access_key,
            secret: &self.secret_key,
            session: None,
        };
        let answer = self
            .post(&own, "sts", "application/x-www-form-urlencoded", None, body)
            .await?
            .map_err(|_| unanswered())?;
        let found = &answer["AssumeRoleResponse"]["AssumeRoleResult"]["Credentials"];
        let text = |name: &str| found[name].as_str().map(str::to_owned).ok_or_else(unanswered);
        Ok(Some((
            text("AccessKeyId")?,
            text("SecretAccessKey")?,
            text("SessionToken")?,
        )))
    }

    async fn call(&self, action: &str, input: Value) -> Result<Answer, Error> {
        let role = self.role().await?;
        let keys = match &role {
            Some((id, secret, session)) => Keys {
                id,
                secret,
                session: Some(session),
            },
            None => Keys {
                id: &self.access_key,
                secret: &self.secret_key,
                session: None,
            },
        };
        let target = format!("secretsmanager.{action}");
        let content = "application/x-amz-json-1.1";
        self.post(&keys, "secretsmanager", content, Some(&target), input.to_string())
            .await
    }

    /// `name`, `name#key` for one field of a JSON secret, `name#key#version` or `name##version` for
    /// one version rather than the current one.
    pub(super) async fn read(&self, reference: &str) -> Result<String, Error> {
        let mut parts = reference.splitn(3, '#');
        let (name, key, version) = (parts.next(), parts.next(), parts.next());
        let mut input = json!({ "SecretId": name });
        if let Some(version) = version.filter(|v| !v.is_empty()) {
            input["VersionId"] = version.into();
        }
        let answer = self
            .call("GetSecretValue", input)
            .await?
            .map_err(|_| bad("AWS has no secret under that reference"))?;
        let text = answer["SecretString"].as_str().unwrap_or_default();
        let found = match key.filter(|k| !k.is_empty()) {
            Some(key) => serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|fields| fields[key].as_str().map(str::to_owned)),
            None => Some(text.to_owned()),
        };
        found
            .filter(|value| !value.is_empty())
            .ok_or(bad("AWS has no text under that reference"))
    }

    /// A new version of the secret `name`, which is made first when it does not exist.
    pub(super) async fn write(&self, name: &str, value: &str) -> Result<(), Error> {
        // AWS asks callers without its SDK to name each request, so that a retry is not a change.
        let mut once = [0_u8; 16];
        getrandom::fill(&mut once).map_err(|_| unanswered())?;
        let once = hex::encode(once);
        let put = json!({ "SecretId": name, "SecretString": value, "ClientRequestToken": once });
        match self.call("PutSecretValue", put).await? {
            Ok(_) => Ok(()),
            Err(kind) if kind == "ResourceNotFoundException" => {
                let mut create = json!({ "Name": name, "SecretString": value, "ClientRequestToken": once });
                if !self.kms_key_id.is_empty() {
                    create["KmsKeyId"] = self.kms_key_id.as_str().into();
                }
                self.call("CreateSecret", create).await?.map_err(|_| unanswered())?;
                Ok(())
            }
            Err(_) => Err(unanswered()),
        }
    }

    /// Gone at once, as with Vault, so that the name can be used again.
    pub(super) async fn erase(&self, name: &str) -> Result<(), Error> {
        let input = json!({ "SecretId": name, "ForceDeleteWithoutRecovery": true });
        match self.call("DeleteSecret", input).await? {
            Ok(_) => Ok(()),
            Err(kind) if kind == "ResourceNotFoundException" => Ok(()),
            Err(_) => Err(unanswered()),
        }
    }

    pub(super) async fn test(&self) -> Result<(), Error> {
        let answer = self.call("ListSecrets", json!({ "MaxResults": 1 })).await?;
        answer.map(drop).map_err(|_| unanswered())
    }
}
