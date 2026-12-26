//! Where images of notifications go so that others can load them: a local directory, WebDAV,
//! Amazon S3 (or compatible), Azure Blob Storage or Google Cloud Storage.
//! Dependencies: ZENITH_EXTERNAL_IMAGE_STORAGE_* variables, reqwest, hmac, ring.
//! Main: `Storage::read`, `Storage::upload`, `router`. Side effects: files or HTTP uploads.
//! The keys stay in the environment and are never copied into the database.

use crate::data::egress::Outgoing as _;
use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, bail, ensure};
use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use reqwest::{Method, Url};
use ring::{rand::SystemRandom, signature};
use serde_json::Value;
use sha2::{Digest, Sha256};

const WEEK: i64 = 7 * 24 * 3600;
const AZURE_VERSION: &str = "2020-10-02";
const LOCAL_PATH: &str = "/public/img/attachments";

pub enum Storage {
    Local {
        dir: PathBuf,
        root: String,
        /// How long a picture stays, `None` for good.
        keep: Option<std::time::Duration>,
    },
    Webdav {
        url: String,
        login: Option<(String, String)>,
        public: Option<String>,
    },
    S3 {
        /// The address of the bucket, without a trailing slash.
        bucket: String,
        region: String,
        access: String,
        secret: String,
        prefix: String,
        /// Seconds a presigned link lives, `None` for the plain address.
        expires: Option<i64>,
    },
    Azure {
        account: String,
        key: Vec<u8>,
        container: String,
        /// Days a signed link lives, `None` for the plain address.
        days: Option<i64>,
    },
    Gcs {
        bucket: String,
        prefix: String,
        email: String,
        key: Arc<signature::RsaKeyPair>,
        /// Seconds a signed link lives, `None` for the plain address.
        expires: Option<i64>,
    },
}

/// One upload: what to send and the address others load the image from.
struct Upload {
    method: Method,
    url: String,
    headers: Vec<(&'static str, String)>,
    link: String,
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    // Any key length is valid for HMAC.
    let mut mac = <Hmac<Sha256>>::new_from_slice(key).expect("HMAC takes any key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Percent encoding as signatures want it: only unreserved characters stay.
fn encode(text: &str, keep_slash: bool) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => char::from(b).to_string(),
            b'/' if keep_slash => "/".into(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn host_of(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    url.port()
        .map_or_else(|| host.to_owned(), |port| format!("{host}:{port}"))
}

/// A presigned URL of the version 4 kind, which S3 and Cloud Storage share.
/// `scheme` is the prefix of the parameter names and `sign` turns the text into hex.
struct Presign<'a> {
    method: &'a str,
    url: &'a str,
    scheme: (&'a str, &'a str, &'a str),
    identity: &'a str,
    region: &'a str,
    expires: i64,
    now: DateTime<Utc>,
}

impl Presign<'_> {
    fn url(&self, sign: impl FnOnce(&str, &str) -> anyhow::Result<String>) -> anyhow::Result<String> {
        let parsed = Url::parse(self.url)?;
        let (prefix, algorithm, request) = self.scheme;
        let service = if prefix == "X-Amz" { "s3" } else { "storage" };
        let time = self.now.format("%Y%m%dT%H%M%SZ").to_string();
        let scope = format!("{}/{}/{service}/{request}", &time[..8], self.region);
        // Already in the order the signature wants.
        let query = [
            ("Algorithm", algorithm.to_owned()),
            ("Credential", format!("{}/{scope}", self.identity)),
            ("Date", time.clone()),
            ("Expires", self.expires.to_string()),
            ("SignedHeaders", "host".to_owned()),
        ]
        .map(|(name, value)| format!("{prefix}-{name}={}", encode(&value, false)))
        .join("&");
        let canonical = format!(
            "{}\n{}\n{query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
            self.method,
            parsed.path(),
            host_of(&parsed)
        );
        let text = format!(
            "{algorithm}\n{time}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical))
        );
        let signature = sign(&scope, &text)?;
        Ok(format!("{}?{query}&{prefix}-Signature={signature}", self.url))
    }
}

/// A duration such as `30m`, `12h` or `7d`.
fn seconds(text: &str) -> Option<i64> {
    match text.strip_suffix('d') {
        Some(days) => days.parse::<i64>().ok().map(|d| d.saturating_mul(24 * 3600)),
        None => crate::alerting::duration(text),
    }
}

/// The life of a signed link, at most a week.
fn lifetime(text: &str) -> anyhow::Result<i64> {
    seconds(text)
        .filter(|s| (1..=WEEK).contains(s))
        .context("a link lives at most 7d, written like 30m, 12h or 7d")
}

fn web(name: &str, url: &str) -> anyhow::Result<String> {
    let parsed = Url::parse(url).with_context(|| format!("{name} is not a URL"))?;
    ensure!(matches!(parsed.scheme(), "http" | "https"), "{name} is not an http URL");
    Ok(url.trim_end_matches('/').to_owned())
}

fn folder(path: Option<String>) -> String {
    match path.as_deref().map(|p| p.trim_matches('/')) {
        Some(path) if !path.is_empty() => format!("{path}/"),
        _ => String::new(),
    }
}

impl Storage {
    /// The chosen provider, `None` when none is set. A wrong setting is an error.
    pub fn read(env: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<Self>> {
        let get = |key: &str| {
            let name = format!("ZENITH_EXTERNAL_IMAGE_STORAGE_{}", key.replace('.', "_").to_uppercase());
            env(&name).filter(|v| !v.is_empty())
        };
        let Some(provider) = get("provider") else {
            return Ok(None);
        };
        let need = |key: &str| get(key).with_context(|| format!("external_image_storage.{key} is not set"));
        let on = |key: &str| get(key).as_deref() == Some("true");
        Ok(Some(match provider.as_str() {
            "local" => Self::Local {
                dir: get("local.path").map(Into::into).unwrap_or_else(|| {
                    let data = env("ZENITH_PATHS_DATA").filter(|v| !v.is_empty());
                    std::path::Path::new(data.as_deref().unwrap_or("data")).join("images")
                }),
                root: web(
                    "ZENITH_SERVER_ROOT_URL",
                    &env("ZENITH_SERVER_ROOT_URL").context("local images need ZENITH_SERVER_ROOT_URL")?,
                )?,
                keep: match env("ZENITH_PATHS_TEMP_DATA_LIFETIME").filter(|v| !v.is_empty()) {
                    None => Some(std::time::Duration::from_secs(24 * 3600)),
                    Some(text) if text == "0" => None,
                    Some(text) => Some(
                        seconds(&text)
                            .and_then(|s| u64::try_from(s).ok())
                            .filter(|s| *s > 0)
                            .map(std::time::Duration::from_secs)
                            .context("ZENITH_PATHS_TEMP_DATA_LIFETIME is 0 or a duration such as 24h or 7d")?,
                    ),
                },
            },
            "webdav" => Self::Webdav {
                url: web("external_image_storage.webdav.url", &need("webdav.url")?)?,
                login: get("webdav.username").map(|user| (user, get("webdav.password").unwrap_or_default())),
                public: get("webdav.public_url"),
            },
            "s3" => {
                // `bucket_url` is the older way to name bucket and region at once.
                let given = get("s3.bucket_url")
                    .map(|url| web("external_image_storage.s3.bucket_url", &url))
                    .transpose()?;
                let region = get("s3.region").unwrap_or_else(|| "us-east-1".into());
                let bucket = match given {
                    Some(url) => url,
                    None => {
                        let bucket = need("s3.bucket")?;
                        match get("s3.endpoint") {
                            Some(endpoint) => {
                                let endpoint = web("external_image_storage.s3.endpoint", &endpoint)?;
                                if on("s3.path_style_access") {
                                    format!("{endpoint}/{bucket}")
                                } else {
                                    endpoint.replacen("://", &format!("://{bucket}."), 1)
                                }
                            }
                            None if on("s3.path_style_access") => format!("https://s3.{region}.amazonaws.com/{bucket}"),
                            None => format!("https://{bucket}.s3.{region}.amazonaws.com"),
                        }
                    }
                };
                let expires = on("s3.enable_presigned_urls")
                    .then(|| lifetime(&get("s3.presigned_url_expiration").unwrap_or_else(|| "7d".into())))
                    .transpose()?;
                Self::S3 {
                    bucket,
                    region,
                    access: need("s3.access_key")?,
                    secret: need("s3.secret_key")?,
                    prefix: folder(get("s3.path")),
                    expires,
                }
            }
            "azure_blob" => Self::Azure {
                account: need("azure_blob.account_name")?,
                key: STANDARD
                    .decode(need("azure_blob.account_key")?)
                    .context("external_image_storage.azure_blob.account_key is not base64")?,
                container: need("azure_blob.container_name")?,
                days: match get("azure_blob.sas_token_expiration_days") {
                    Some(days) => Some(days.parse::<i64>().context("sas_token_expiration_days is a number")?)
                        .filter(|days| (1..=3650).contains(days)),
                    None => None,
                },
            },
            "gcs" => {
                let path = need("gcs.key_file")?;
                let file = std::fs::read(&path).context("external_image_storage.gcs.key_file cannot be read")?;
                let file: Value = serde_json::from_slice(&file).context("the key file is not JSON")?;
                let text = |key: &str| file[key].as_str().with_context(|| format!("the key file has no {key}"));
                let pem: String = text("private_key")?
                    .lines()
                    .filter(|l| !l.starts_with("-----"))
                    .collect();
                let der = STANDARD.decode(pem).context("the private key is not PEM")?;
                let Ok(key) = signature::RsaKeyPair::from_pkcs8(&der) else {
                    bail!("the private key is not an RSA key");
                };
                let expires = on("gcs.enable_signed_urls")
                    .then(|| lifetime(&get("gcs.signed_url_expiration").unwrap_or_else(|| "7d".into())))
                    .transpose()?;
                Self::Gcs {
                    bucket: need("gcs.bucket")?,
                    prefix: folder(get("gcs.path")),
                    email: text("client_email")?.to_owned(),
                    key: Arc::new(key),
                    expires,
                }
            }
            _ => bail!("external_image_storage.provider is local, webdav, s3, azure_blob or gcs"),
        }))
    }

    /// The request that stores `png` under `name`. The local directory needs none.
    fn request(&self, name: &str, length: usize, hash: &str, now: DateTime<Utc>) -> anyhow::Result<Upload> {
        let mut headers = vec![("content-type", "image/png".to_owned())];
        let (url, link) = match self {
            Self::Local { root, .. } => (String::new(), format!("{root}{LOCAL_PATH}/{name}")),
            Self::Webdav { url, login, public } => {
                if let Some((user, password)) = login {
                    headers.push((
                        "authorization",
                        format!("Basic {}", STANDARD.encode(format!("{user}:{password}"))),
                    ));
                }
                let target = format!("{url}/{name}");
                let link = match public {
                    Some(public) if public.contains("${file}") => public.replace("${file}", name),
                    Some(public) => format!("{}/{name}", public.trim_end_matches('/')),
                    None => target.clone(),
                };
                (target, link)
            }
            Self::S3 {
                bucket,
                region,
                access,
                secret,
                prefix,
                expires,
            } => {
                let url = format!("{bucket}/{}", encode(&format!("{prefix}{name}"), true));
                let parsed = Url::parse(&url)?;
                let time = now.format("%Y%m%dT%H%M%SZ").to_string();
                let date = &time[..8];
                let sign = |scope: &str, text: &str| {
                    let key = scope
                        .split('/')
                        .fold(format!("AWS4{secret}").into_bytes(), |key, part| hmac(&key, part));
                    Ok(hex::encode(hmac(&key, text)))
                };
                let signed = "content-type;host;x-amz-content-sha256;x-amz-date";
                let canonical = format!(
                    "PUT\n{}\n\ncontent-type:image/png\nhost:{}\nx-amz-content-sha256:{hash}\nx-amz-date:{time}\n\n{signed}\n{hash}",
                    parsed.path(),
                    host_of(&parsed)
                );
                let scope = format!("{date}/{region}/s3/aws4_request");
                let text = format!(
                    "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
                    hex::encode(Sha256::digest(canonical))
                );
                let authorization = format!(
                    "AWS4-HMAC-SHA256 Credential={access}/{scope}, SignedHeaders={signed}, Signature={}",
                    sign(&scope, &text)?
                );
                headers.extend([
                    ("x-amz-content-sha256", hash.to_owned()),
                    ("x-amz-date", time.clone()),
                    ("authorization", authorization),
                ]);
                let link = match expires {
                    Some(expires) => Presign {
                        method: "GET",
                        url: &url,
                        scheme: ("X-Amz", "AWS4-HMAC-SHA256", "aws4_request"),
                        identity: access,
                        region,
                        expires: *expires,
                        now,
                    }
                    .url(sign)?,
                    None => url.clone(),
                };
                (url, link)
            }
            Self::Azure {
                account,
                key,
                container,
                days,
            } => {
                let url = format!("https://{account}.blob.core.windows.net/{container}/{name}");
                let date = now.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
                let sign = |text: &str| STANDARD.encode(hmac(key, text));
                let text = format!(
                    "PUT\n\n\n{length}\n\nimage/png\n\n\n\n\n\n\nx-ms-blob-type:BlockBlob\nx-ms-date:{date}\n\
                     x-ms-version:{AZURE_VERSION}\n/{account}/{container}/{name}"
                );
                headers.extend([
                    ("x-ms-blob-type", "BlockBlob".to_owned()),
                    ("x-ms-date", date),
                    ("x-ms-version", AZURE_VERSION.to_owned()),
                    ("authorization", format!("SharedKey {account}:{}", sign(&text))),
                ]);
                let link = match days {
                    Some(days) => {
                        let until = (now + Duration::days(*days)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
                        // Permission, start, expiry, resource, then the fields left empty.
                        let text = format!(
                            "r\n\n{until}\n/blob/{account}/{container}/{name}\n\n\nhttps\n{AZURE_VERSION}\nb\n\n\n\n\n\n"
                        );
                        format!(
                            "{url}?sv={AZURE_VERSION}&sr=b&sp=r&spr=https&se={}&sig={}",
                            encode(&until, false),
                            encode(&sign(&text), false)
                        )
                    }
                    None => url.clone(),
                };
                (url, link)
            }
            Self::Gcs {
                bucket,
                prefix,
                email,
                key,
                expires,
            } => {
                let plain = format!(
                    "https://storage.googleapis.com/{bucket}/{}",
                    encode(&format!("{prefix}{name}"), true)
                );
                let presign = |method, expires| {
                    Presign {
                        method,
                        url: &plain,
                        scheme: ("X-Goog", "GOOG4-RSA-SHA256", "goog4_request"),
                        identity: email,
                        region: "auto",
                        expires,
                        now,
                    }
                    .url(|_, text| {
                        let mut signed = vec![0; key.public().modulus_len()];
                        key.sign(
                            &signature::RSA_PKCS1_SHA256,
                            &SystemRandom::new(),
                            text.as_bytes(),
                            &mut signed,
                        )
                        .map_err(|_| anyhow::anyhow!("the private key cannot sign"))?;
                        Ok(hex::encode(signed))
                    })
                };
                // The upload signs itself the same way, so no access token is fetched.
                let upload = presign("PUT", 600)?;
                let link = match expires {
                    Some(expires) => presign("GET", *expires)?,
                    None => plain.clone(),
                };
                (upload, link)
            }
        };
        Ok(Upload {
            method: Method::PUT,
            url,
            headers,
            link,
        })
    }

    /// Stores the image under a name nobody can guess and returns its address.
    pub async fn upload(&self, png: Vec<u8>) -> anyhow::Result<String> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)?;
        let name = format!("{}.png", hex::encode(random));
        let hash = hex::encode(Sha256::digest(&png));
        let upload = self.request(&name, png.len(), &hash, Utc::now())?;
        if let Self::Local { dir, .. } = self {
            tokio::fs::create_dir_all(dir).await?;
            tokio::fs::write(dir.join(&name), png).await?;
            return Ok(upload.link);
        }
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let mut request = client.request(upload.method, &upload.url).body(png);
        for (name, value) in upload.headers {
            request = request.header(name, value);
        }
        // The address can hold a signature, so it stays out of the error.
        let response = request.send_cleaned().await.map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status().is_success(),
            "the image storage answered {}",
            response.status()
        );
        Ok(upload.link)
    }
}

/// Removes local pictures that are older than their lifetime, once an hour.
pub fn sweep(storage: Option<Arc<Storage>>) {
    let Some(Storage::Local {
        dir, keep: Some(keep), ..
    }) = storage.as_deref()
    else {
        return;
    };
    let (dir, keep) = (dir.clone(), *keep);
    tokio::spawn(async move {
        let mut clock = tokio::time::interval(std::time::Duration::from_secs(3600).min(keep));
        loop {
            clock.tick().await;
            if let Err(error) = remove_old(&dir, keep).await {
                tracing::warn!(%error, "old pictures were not removed");
            }
        }
    });
}

async fn remove_old(dir: &std::path::Path, keep: std::time::Duration) -> std::io::Result<()> {
    let mut files = match tokio::fs::read_dir(dir).await {
        // Nothing was stored yet.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        found => found?,
    };
    while let Some(file) = files.next_entry().await? {
        // Only what `upload` made, the directory may hold other files.
        if !file.file_name().to_str().is_some_and(ours) {
            continue;
        }
        let age = file.metadata().await?.modified()?.elapsed().unwrap_or_default();
        if age >= keep {
            tokio::fs::remove_file(file.path()).await?;
        }
    }
    Ok(())
}

/// Whether `upload` could have made this file name.
fn ours(name: &str) -> bool {
    name.strip_suffix(".png")
        .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Serves the images of the local provider. Who has the unguessable name may load one,
/// as chat services fetch them without signing in.
pub fn router<S: Clone + Send + Sync + 'static>(storage: Option<&Storage>) -> Router<S> {
    let Some(Storage::Local { dir, .. }) = storage else {
        return Router::new();
    };
    Router::new()
        .route(&format!("{LOCAL_PATH}/{{name}}"), get(attachment))
        .with_state(Arc::new(dir.clone()))
}

async fn attachment(State(dir): State<Arc<PathBuf>>, Path(name): Path<String>) -> Response {
    // Only names that `upload` makes are opened, so no path leaves the directory.
    if !ours(&name) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match tokio::fs::read(dir.join(&name)).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "image/png")], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use rsa::pkcs8::{EncodePrivateKey as _, LineEnding};
    use tower::ServiceExt as _;

    fn storage(pairs: &[(&str, &str)]) -> anyhow::Result<Option<Storage>> {
        Storage::read(|name| {
            let found = pairs.iter().find(|(key, _)| {
                name == *key
                    || name == format!("ZENITH_EXTERNAL_IMAGE_STORAGE_{}", key.replace('.', "_").to_uppercase())
            });
            found.map(|pair| pair.1.to_owned())
        })
    }

    fn upload(pairs: &[(&str, &str)]) -> Upload {
        let now = "2013-05-24T00:00:00Z".parse().unwrap();
        let storage = storage(pairs).unwrap().unwrap();
        storage.request("a.png", 3, "abc", now).unwrap()
    }

    fn header<'a>(upload: &'a Upload, name: &str) -> &'a str {
        &upload.headers.iter().find(|h| h.0 == name).unwrap().1
    }

    #[test]
    fn nothing_is_set_or_something_is_wrong() {
        assert!(storage(&[]).unwrap().is_none());
        for pairs in [
            &[("provider", "ftp")][..],
            &[("provider", "webdav")],
            &[("provider", "webdav"), ("webdav.url", "file:///etc")],
            &[("provider", "s3"), ("s3.bucket", "b")],
            &[("provider", "local")],
        ] {
            assert!(storage(pairs).is_err(), "{pairs:?}");
        }
    }

    #[test]
    fn local_images_go_under_the_data_path() {
        let found = storage(&[
            ("provider", "local"),
            ("ZENITH_PATHS_DATA", "/srv/zenith"),
            ("ZENITH_SERVER_ROOT_URL", "https://z.test"),
        ]);
        let Ok(Some(Storage::Local { dir, .. })) = found else {
            panic!("local storage was not chosen");
        };
        assert_eq!(dir, std::path::Path::new("/srv/zenith/images"));
    }

    #[test]
    fn signature_matches_the_example_of_the_s3_documentation() {
        let url = Presign {
            method: "GET",
            url: "https://examplebucket.s3.amazonaws.com/test.txt",
            scheme: ("X-Amz", "AWS4-HMAC-SHA256", "aws4_request"),
            identity: "AKIAIOSFODNN7EXAMPLE",
            region: "us-east-1",
            expires: 86400,
            now: "2013-05-24T00:00:00Z".parse().unwrap(),
        }
        .url(|scope, text| {
            let start = b"AWS4wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_vec();
            let key = scope.split('/').fold(start, |key, part| hmac(&key, part));
            Ok(hex::encode(hmac(&key, text)))
        })
        .unwrap();
        assert!(
            url.ends_with("X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"),
            "{url}"
        );
    }

    #[test]
    fn s3_addresses_and_links() {
        let base = [
            ("provider", "s3"),
            ("s3.bucket", "pics"),
            ("s3.region", "eu-west-1"),
            ("s3.access_key", "AK"),
            ("s3.secret_key", "SK"),
            ("s3.path", "/alerts/"),
        ];
        let with = |extra: &[(&str, &str)]| upload(&[&base[..], extra].concat());
        let plain = with(&[]);
        assert_eq!(plain.url, "https://pics.s3.eu-west-1.amazonaws.com/alerts/a.png");
        assert_eq!(plain.link, plain.url);
        assert!(header(&plain, "authorization").contains("Credential=AK/20130524/eu-west-1/s3/aws4_request"));
        let minio = with(&[("s3.endpoint", "http://minio:9000"), ("s3.path_style_access", "true")]);
        assert_eq!(minio.url, "http://minio:9000/pics/alerts/a.png");
        let hosted = with(&[("s3.endpoint", "https://store.test")]);
        assert_eq!(hosted.url, "https://pics.store.test/alerts/a.png");
        let named = with(&[("s3.bucket_url", "https://old.s3.test/")]);
        assert_eq!(named.url, "https://old.s3.test/alerts/a.png");
        let signed = with(&[
            ("s3.enable_presigned_urls", "true"),
            ("s3.presigned_url_expiration", "2h"),
        ]);
        assert!(signed.link.contains("X-Amz-Expires=7200&") && signed.link.contains("X-Amz-Signature="));
        assert!(!signed.link.contains("SK"));
    }

    #[test]
    fn webdav_and_azure_requests() {
        let dav = [
            ("provider", "webdav"),
            ("webdav.url", "https://dav.test/up/"),
            ("webdav.username", "u"),
            ("webdav.password", "p"),
        ];
        let plain = upload(&dav);
        assert_eq!(plain.url, "https://dav.test/up/a.png");
        assert_eq!(plain.link, plain.url);
        assert_eq!(header(&plain, "authorization"), "Basic dTpw");
        let public = upload(&[&dav[..], &[("webdav.public_url", "https://cdn.test/s?f=${file}")]].concat());
        assert_eq!(public.link, "https://cdn.test/s?f=a.png");

        let azure = [
            ("provider", "azure_blob"),
            ("azure_blob.account_name", "acc"),
            ("azure_blob.account_key", "a2V5"),
            ("azure_blob.container_name", "pics"),
        ];
        let plain = upload(&azure);
        assert_eq!(plain.url, "https://acc.blob.core.windows.net/pics/a.png");
        assert_eq!(plain.link, plain.url);
        assert!(header(&plain, "authorization").starts_with("SharedKey acc:"));
        assert_eq!(header(&plain, "x-ms-date"), "Fri, 24 May 2013 00:00:00 GMT");
        let signed = upload(&[&azure[..], &[("azure_blob.sas_token_expiration_days", "2")]].concat());
        assert!(
            signed.link.contains("se=2013-05-26T00%3A00%3A00Z&sig="),
            "{}",
            signed.link
        );
    }

    #[test]
    fn gcs_signs_with_the_key_file() {
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let file = std::env::temp_dir().join(format!("zenith-gcs-{}.json", std::process::id()));
        let body = serde_json::json!({ "client_email": "bot@p.test", "private_key": pem.as_str() });
        std::fs::write(&file, body.to_string()).unwrap();
        let base = [
            ("provider", "gcs"),
            ("gcs.bucket", "pics"),
            ("gcs.path", "alerts"),
            ("gcs.key_file", file.to_str().unwrap()),
        ];
        let plain = upload(&base);
        assert_eq!(plain.link, "https://storage.googleapis.com/pics/alerts/a.png");
        assert!(
            plain
                .url
                .contains("X-Goog-Credential=bot%40p.test%2F20130524%2Fauto%2Fstorage%2Fgoog4_request")
        );
        let signed = upload(
            &[
                &base[..],
                &[("gcs.enable_signed_urls", "true"), ("gcs.signed_url_expiration", "1d")],
            ]
            .concat(),
        );
        assert!(signed.link.contains("X-Goog-Expires=86400&") && signed.link.contains("X-Goog-Signature="));
        std::fs::remove_file(file).unwrap();
    }

    #[tokio::test]
    async fn webdav_upload_reaches_the_server() {
        let router = Router::new().route(
            "/{name}",
            axum::routing::put(|body: axum::body::Bytes| async move {
                if body.as_ref() == b"png" {
                    StatusCode::CREATED
                } else {
                    StatusCode::BAD_REQUEST
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let storage = storage(&[("provider", "webdav"), ("webdav.url", &url)])
            .unwrap()
            .unwrap();
        assert!(storage.upload(b"png".to_vec()).await.unwrap().starts_with(&url));
        assert!(storage.upload(b"other".to_vec()).await.is_err());
    }

    #[tokio::test]
    async fn local_images_are_stored_and_served_by_name_only() {
        let dir = std::env::temp_dir().join(format!("zenith-images-{}", std::process::id()));
        let storage = storage(&[
            ("provider", "local"),
            ("local.path", dir.to_str().unwrap()),
            ("ZENITH_SERVER_ROOT_URL", "https://z.test/tools/zenith/"),
        ])
        .unwrap()
        .unwrap();
        let link = storage.upload(b"png".to_vec()).await.unwrap();
        let path = link.strip_prefix("https://z.test/tools/zenith").unwrap().to_owned();
        let served = router::<()>(Some(&storage));
        let status = |path: String| {
            let served = served.clone();
            async move {
                let request = Request::get(path).body(Body::empty()).unwrap();
                served.oneshot(request).await.unwrap().status()
            }
        };
        assert_eq!(status(path).await, 200);
        assert_eq!(status(format!("{LOCAL_PATH}/..%2Fsecret.png")).await, 404);
        // Never opened, or this would read without end.
        assert_eq!(status(format!("{LOCAL_PATH}/%2Fdev%2Fzero")).await, 404);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn old_local_pictures_are_removed_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("zenith-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let picture = dir.join(format!("{}.png", "a".repeat(32)));
        let other = dir.join("keep.png");
        for file in [&picture, &other] {
            std::fs::write(file, b"x").unwrap();
        }
        remove_old(&dir, std::time::Duration::from_secs(3600)).await.unwrap();
        assert!(picture.exists());
        remove_old(&dir, std::time::Duration::ZERO).await.unwrap();
        assert!(!picture.exists() && other.exists());
        remove_old(&dir.join("none"), std::time::Duration::ZERO).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();

        let local = [("provider", "local"), ("ZENITH_SERVER_ROOT_URL", "https://z.test")];
        let kept = |value: &str| {
            let pairs = [&local[..], &[("ZENITH_PATHS_TEMP_DATA_LIFETIME", value)]].concat();
            match storage(&pairs) {
                Ok(Some(Storage::Local { keep, .. })) => Ok(keep.map(|k| k.as_secs())),
                _ => Err(()),
            }
        };
        assert_eq!(kept(""), Ok(Some(86400)));
        assert_eq!(kept("2d"), Ok(Some(172800)));
        assert_eq!(kept("0"), Ok(None));
        assert_eq!(kept("soon"), Err(()));
    }
}
