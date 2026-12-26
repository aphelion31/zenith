//! Where repository files come from and go to besides an archive address: the GitHub API and a
//! folder under `paths.provisioning`.
//! Dependencies: data (guarded HTTP), server_setting (`paths.provisioning`).
//! Main functions: slug, tarball, put, read_folder, write_folder. Side effects: HTTP requests,
//! reads and writes files below `paths.provisioning/repositories`.

use crate::data::egress::Outgoing as _;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Method, Response, Url, header};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{data::http, platform};

/// The API root and `owner/name` of a repository address such as `https://github.com/owner/name`.
/// Other hosts are GitHub Enterprise, whose API is below `/api/v3`.
pub(super) fn slug(address: &str) -> Option<(String, String)> {
    let url = Url::parse(address).ok()?;
    let parts: Vec<&str> = url.path_segments()?.filter(|part| !part.is_empty()).collect();
    let [owner, name] = parts[..] else {
        return None;
    };
    let api = match url.host_str()? {
        "github.com" => "https://api.github.com".to_owned(),
        _ => format!("{}/api/v3", url.origin().ascii_serialization()),
    };
    Some((api, format!("{owner}/{}", name.trim_end_matches(".git"))))
}

/// A branch name that cannot leave its place in an API address.
pub(super) fn branch_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('/')
        && !name.ends_with('/')
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

struct Api {
    client: Client,
    repository: String,
    token: String,
}

impl Api {
    async fn open(address: &str, token: &str) -> Result<Self, String> {
        let (api, name) = slug(address).ok_or("That is not the address of a repository")?;
        Ok(Self {
            client: http::guarded_client(&api).await?,
            repository: format!("{api}/repos/{name}"),
            token: token.to_owned(),
        })
    }

    async fn send(&self, method: Method, rest: &str, body: Option<Value>) -> Result<Response, String> {
        let mut request = self
            .client
            .request(method, format!("{}/{rest}", self.repository))
            .header(header::ACCEPT, "application/vnd.github+json");
        if !self.token.is_empty() {
            request = request.bearer_auth(&self.token);
        }
        if let Some(body) = body {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(body.to_string());
        }
        request
            .send_cleaned()
            .await
            .map_err(|_| "The repository host was not reached".into())
    }

    /// The answer of a request that has to succeed.
    async fn ask(&self, method: Method, rest: &str, body: Option<Value>) -> Result<Value, String> {
        let response = self.send(method, rest, body).await?;
        if !response.status().is_success() {
            return Err(format!("The repository host answered {}", response.status().as_u16()));
        }
        response
            .json()
            .await
            .map_err(|_| "The repository host sent no JSON".into())
    }
}

/// The request for the archive of a branch. The API redirects to where the archive is, once, and
/// the token does not travel to another host.
pub(super) async fn tarball(address: &str, token: &str, branch: &str) -> Result<Response, String> {
    let api = Api::open(address, token).await?;
    let response = api.send(Method::GET, &format!("tarball/{branch}"), None).await?;
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|to| to.to_str().ok())
        .map(str::to_owned);
    let Some(location) = location.filter(|_| response.status().is_redirection()) else {
        return Ok(response);
    };
    let from = response.url().clone();
    let to = from.join(&location).map_err(|_| "The redirect leads nowhere")?;
    let mut request = http::guarded_client(to.as_str()).await?.get(to.clone());
    if to.origin() == from.origin() && !token.is_empty() {
        request = request.bearer_auth(token);
    }
    request
        .send_cleaned()
        .await
        .map_err(|_| "The repository host was not reached".into())
}

/// The names of the first hundred branches.
pub(super) async fn branches(address: &str, token: &str) -> Result<Vec<String>, String> {
    let api = Api::open(address, token).await?;
    let found = api.ask(Method::GET, "branches?per_page=100", None).await?;
    let found = found.as_array().ok_or("The repository host sent no list")?;
    Ok(found
        .iter()
        .filter_map(|branch| branch["name"].as_str().map(str::to_owned))
        .collect())
}

/// Asks the host to call `url` at every push, and returns the id of the hook.
pub(super) async fn add_hook(address: &str, token: &str, url: &str, secret: &str) -> Result<i64, String> {
    let api = Api::open(address, token).await?;
    let hook = json!({ "name": "web", "active": true, "events": ["push", "pull_request"],
                       "config": { "url": url, "secret": secret, "content_type": "json" } });
    let made = api.ask(Method::POST, "hooks", Some(hook)).await?;
    made["id"]
        .as_i64()
        .ok_or_else(|| "The repository host gave no hook".into())
}

pub(super) async fn remove_hook(address: &str, token: &str, id: i64) -> Result<(), String> {
    let api = Api::open(address, token).await?;
    let answer = api.send(Method::DELETE, &format!("hooks/{id}"), None).await?;
    match answer.status().as_u16() {
        200..300 | 404 => Ok(()),
        status => Err(format!("The repository host answered {status}")),
    }
}

/// The files a pull request adds or changes, the first hundred.
pub(super) async fn changed(address: &str, token: &str, number: i64) -> Result<Vec<String>, String> {
    let api = Api::open(address, token).await?;
    let found = api
        .ask(Method::GET, &format!("pulls/{number}/files?per_page=100"), None)
        .await?;
    let found = found.as_array().ok_or("The repository host sent no list")?;
    Ok(found
        .iter()
        .filter(|file| file["status"] != "removed")
        .filter_map(|file| file["filename"].as_str().map(str::to_owned))
        .collect())
}

/// The text of a file as it is at a commit.
pub(super) async fn content(address: &str, token: &str, path: &str, commit: &str) -> Result<String, String> {
    let api = Api::open(address, token).await?;
    let contents = contents_of(path)?;
    let found = api.ask(Method::GET, &format!("{contents}?ref={commit}"), None).await?;
    let encoded: String = found["content"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| "The repository host sent no file")?;
    String::from_utf8(bytes).map_err(|_| "The file is not text".into())
}

/// Says something on a pull request.
pub(super) async fn comment(address: &str, token: &str, number: i64, text: &str) -> Result<(), String> {
    let api = Api::open(address, token).await?;
    api.ask(
        Method::POST,
        &format!("issues/{number}/comments"),
        Some(json!({ "body": text })),
    )
    .await?;
    Ok(())
}

/// The address of a file below the repository, its parts escaped.
fn contents_of(path: &str) -> Result<String, String> {
    let mut file = Url::parse("http://path").map_err(|_| "Not an address")?;
    file.path_segments_mut()
        .map_err(|()| "Not an address")?
        .extend(path.split('/'));
    Ok(format!("contents{}", file.path()))
}

/// What one write is: the file, its new content and where it goes.
pub(super) struct Change<'a> {
    pub path: &'a str,
    /// `None` deletes the file.
    pub content: Option<&'a str>,
    pub message: &'a str,
    /// Name and address of who wrote it, the owner of the token when `None`.
    pub author: Option<(&'a str, &'a str)>,
    /// The branch that is read.
    pub base: &'a str,
    /// Another branch to write to, made from `base` and offered as a pull request.
    pub branch: Option<&'a str>,
}

/// Commits one file and returns the address of the pull request, when one was asked for.
pub(super) async fn put(address: &str, token: &str, change: Change<'_>) -> Result<Option<String>, String> {
    let api = Api::open(address, token).await?;
    let branch = change.branch.filter(|branch| *branch != change.base);
    if let Some(branch) = branch {
        let base = api
            .ask(Method::GET, &format!("git/ref/heads/{}", change.base), None)
            .await?;
        let there = api.send(Method::GET, &format!("git/ref/heads/{branch}"), None).await?;
        if !there.status().is_success() {
            let new = json!({ "ref": format!("refs/heads/{branch}"), "sha": base["object"]["sha"] });
            api.ask(Method::POST, "git/refs", Some(new)).await?;
        }
    }
    let target = branch.unwrap_or(change.base);
    let contents = contents_of(change.path)?;
    let found = api.send(Method::GET, &format!("{contents}?ref={target}"), None).await?;
    let mut body = json!({ "message": change.message, "branch": target });
    if let Some((name, email)) = change.author {
        body["author"] = json!({ "name": name, "email": email });
    }
    if found.status().is_success() {
        let found: Value = found.json().await.map_err(|_| "The repository host sent no JSON")?;
        body["sha"] = found["sha"].clone();
    }
    let method = match change.content {
        Some(content) => {
            body["content"] = json!(STANDARD.encode(content));
            Method::PUT
        }
        None => Method::DELETE,
    };
    api.ask(method, &contents, Some(body)).await?;
    let Some(branch) = branch else {
        return Ok(None);
    };
    open_pull(&api, branch, change.base, change.message).await
}

async fn open_pull(api: &Api, branch: &str, base: &str, title: &str) -> Result<Option<String>, String> {
    let request = json!({ "title": title, "head": branch, "base": base });
    let opened = api.send(Method::POST, "pulls", Some(request)).await?;
    // The branch has its pull request already.
    if opened.status().as_u16() == 422 {
        return Ok(None);
    }
    if !opened.status().is_success() {
        return Err(format!("The repository host answered {}", opened.status().as_u16()));
    }
    let opened: Value = opened.json().await.map_err(|_| "The repository host sent no JSON")?;
    Ok(opened["html_url"].as_str().map(str::to_owned))
}

/// A pull request for a branch that was pushed over git itself.
pub(super) async fn pull_request(
    address: &str,
    token: &str,
    head: &str,
    base: &str,
    title: &str,
) -> Result<Option<String>, String> {
    open_pull(&Api::open(address, token).await?, head, base, title).await
}

/// A branch offered for merging on GitLab or Bitbucket.
pub(super) struct Request<'a> {
    pub address: &'a str,
    pub token: &'a str,
    /// The Atlassian account of a Bitbucket API token, which its API signs in with.
    pub email: &'a str,
    pub head: &'a str,
    pub base: &'a str,
    pub title: &'a str,
}

/// The origin of a repository address and the path of the project below it.
fn project(address: &str) -> Result<(Url, String), String> {
    let url = Url::parse(address).map_err(|_| "Not an address")?;
    let path = url.path().trim_matches('/').trim_end_matches(".git").to_owned();
    if !path.contains('/') {
        return Err("Give the address of the repository, like https://host/owner/name".into());
    }
    Ok((url, path))
}

/// The address of the new request, or none when the branch has one already.
async fn opened(request: reqwest::RequestBuilder, link: &str) -> Result<Option<String>, String> {
    let answered = request
        .send_cleaned()
        .await
        .map_err(|_| "The repository host was not reached")?;
    if answered.status().as_u16() == 409 {
        return Ok(None);
    }
    if !answered.status().is_success() {
        return Err(format!("The repository host answered {}", answered.status().as_u16()));
    }
    let answered: Value = answered.json().await.map_err(|_| "The repository host sent no JSON")?;
    Ok(answered.pointer(link).and_then(Value::as_str).map(str::to_owned))
}

pub(super) async fn merge_request(change: Request<'_>) -> Result<Option<String>, String> {
    let (mut url, path) = project(change.address)?;
    url.set_path("");
    url.path_segments_mut().map_err(|()| "Not an address")?.clear().extend([
        "api",
        "v4",
        "projects",
        &path,
        "merge_requests",
    ]);
    let body = json!({ "source_branch": change.head, "target_branch": change.base, "title": change.title });
    let client = http::guarded_client(url.as_str()).await?;
    opened(client.post(url).bearer_auth(change.token).json(&body), "/web_url").await
}

/// Bitbucket Cloud, whose API has a host of its own.
pub(super) async fn bitbucket_request(change: Request<'_>) -> Result<Option<String>, String> {
    let (url, path) = project(change.address)?;
    let api = match url.host_str() {
        Some("bitbucket.org") => "https://api.bitbucket.org".to_owned(),
        _ => url.origin().ascii_serialization(),
    };
    let url = format!("{api}/2.0/repositories/{path}/pullrequests");
    let body = json!({ "title": change.title, "source": { "branch": { "name": change.head } },
                       "destination": { "branch": { "name": change.base } } });
    let client = http::guarded_client(&url).await?;
    let request = client.post(&url).json(&body);
    let request = match change.email {
        "" => request.bearer_auth(change.token),
        email => request.basic_auth(email, Some(change.token)),
    };
    opened(request, "/links/html/href").await
}

/// Only plain names, so that nothing outside the folder can be named.
/// Rights are looked up by the text of a path, so it has one spelling only: no empty part, `.`
/// or `..`, which a file system would read past.
pub(super) fn inside(name: &str) -> bool {
    !name.split('/').any(|part| matches!(part, "" | "." | ".."))
}

/// A folder name below `repositories` in the provisioning folder, or a whole path inside one of
/// `paths.permitted_provisioning_paths` or `provisioning.bootstrap_path`. Links are followed
/// before the comparison, so none leads outside.
pub(super) async fn folder(pool: &PgPool, name: &str) -> Result<PathBuf, String> {
    if Path::new(name).is_absolute() {
        let refused = || "That folder may not be read".to_owned();
        let real = std::fs::canonicalize(name).map_err(|_| refused())?;
        let listed = platform::stored(pool, "paths.permitted_provisioning_paths").await;
        let bootstrap = platform::stored(pool, "provisioning.bootstrap_path").await;
        let mut permitted = listed
            .iter()
            .flat_map(|list| list.split('|'))
            .chain(bootstrap.as_deref());
        let holds = |root: &str| {
            Path::new(root.trim()).is_absolute()
                && std::fs::canonicalize(root.trim()).is_ok_and(|root| real.starts_with(root))
        };
        return if permitted.any(holds) { Ok(real) } else { Err(refused()) };
    }
    let root = platform::stored(pool, "paths.provisioning")
        .await
        .ok_or("paths.provisioning is not set")?;
    if !inside(name.strip_suffix('/').unwrap_or(name)) {
        return Err("That is not a folder name".into());
    }
    Ok(Path::new(&root).join("repositories").join(name))
}

/// Every `.json` file below the folder, by its path in it. Links are not followed.
pub(super) async fn read_folder(
    pool: &PgPool,
    name: &str,
    most: usize,
    size: usize,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let root = folder(pool, name).await?;
    let unread = |_| "The folder cannot be read".to_owned();
    let mut found = BTreeMap::new();
    let mut open = vec![root.clone()];
    while let Some(directory) = open.pop() {
        for entry in std::fs::read_dir(directory).map_err(unread)? {
            let entry = entry.map_err(unread)?;
            let kind = entry.file_type().map_err(unread)?;
            let path = entry.path();
            if kind.is_dir() {
                open.push(path);
            } else if kind.is_file() && path.to_str().is_some_and(super::wanted_file) {
                let too_large = entry.metadata().map_err(unread)?.len() > size as u64;
                if (most > 0 && found.len() == most) || too_large {
                    return Err("Too many files, or one that is too large".into());
                }
                let Some(relative) = path.strip_prefix(&root).ok().and_then(Path::to_str) else {
                    continue;
                };
                found.insert(relative.to_owned(), std::fs::read(&path).map_err(unread)?);
            }
        }
    }
    Ok(found)
}

pub(super) async fn write_folder(pool: &PgPool, name: &str, file: &str, content: Option<&str>) -> Result<(), String> {
    let root = folder(pool, name).await?;
    if !inside(file) {
        return Err("That is not a file name".into());
    }
    let path = root.join(file);
    let written = match content {
        Some(content) => path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, content)),
        None => std::fs::remove_file(&path),
    };
    written.map_err(|_| "The file cannot be written".into())
}

/// Whether GitHub refuses a direct push to the branch: a ruleset that asks for a pull request or
/// closes it, or a protection rule that asks for reviews. Rules the token may not read do not count.
pub(super) async fn protected(address: &str, token: &str, branch: &str) -> Result<bool, String> {
    let api = Api::open(address, token).await?;
    let rules = api
        .ask(Method::GET, &format!("rules/branches/{branch}"), None)
        .await
        .unwrap_or_default();
    let closed = rules.as_array().is_some_and(|rules| {
        rules
            .iter()
            .any(|rule| matches!(rule["type"].as_str(), Some("pull_request" | "update")))
    });
    if closed {
        return Ok(true);
    }
    let classic = api
        .ask(Method::GET, &format!("branches/{branch}/protection"), None)
        .await
        .unwrap_or_default();
    Ok(!classic["required_pull_request_reviews"].is_null())
}

/// The latest commits that touched one file, as (when, who, first line of the message).
pub(super) async fn history(address: &str, token: &str, branch: &str, path: &str) -> Result<Vec<[String; 3]>, String> {
    let api = Api::open(address, token).await?;
    let mut query = Url::parse("http://query").map_err(|_| "Not an address")?;
    query
        .query_pairs_mut()
        .append_pair("path", path)
        .append_pair("sha", branch)
        .append_pair("per_page", "30");
    let asked = format!("commits?{}", query.query().unwrap_or_default());
    let found = api.ask(Method::GET, &asked, None).await?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let commits = found.as_array().ok_or("The repository host sent no list")?;
    Ok(commits
        .iter()
        .map(|entry| {
            let commit = &entry["commit"];
            let message = commit["message"].as_str().unwrap_or_default();
            [
                text(&commit["author"]["date"]),
                text(&commit["author"]["name"]),
                message.lines().next().unwrap_or_default().to_owned(),
            ]
        })
        .collect())
}

#[cfg(test)]
mod hook_tests {
    #[tokio::test]
    async fn a_webhook_is_added_and_a_missing_one_counts_as_removed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/team/boards", listener.local_addr().unwrap());
        let host = axum::Router::new().route(
            "/api/v3/repos/team/boards/hooks",
            axum::routing::post(async |body: String| {
                assert!(
                    body.contains("https://z.example/hook") && body.contains("push"),
                    "{body}"
                );
                (axum::http::StatusCode::CREATED, r#"{"id":42}"#)
            }),
        );
        tokio::spawn(async move { axum::serve(listener, host).await });
        let added = super::add_hook(&address, "t", "https://z.example/hook", "s").await;
        assert_eq!(added, Ok(42));
        assert_eq!(super::remove_hook(&address, "t", 42).await, Ok(()));
    }
}
