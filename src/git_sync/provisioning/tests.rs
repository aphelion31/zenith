//! A repository added, read and removed the way upstream's provisioning page does it, reading an
//! archive served on the loopback address.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::tests::call;

const ADMIN: Option<&str> = Some("superadmin");
const BASE: &str = "/apis/provisioning.grafana.app/v0alpha1/namespaces/default";

/// A `.tar.gz` as a repository host makes it: one top folder, then the files.
fn archive(files: &[(&str, &str)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, text) in files {
        let mut header = [0u8; 512];
        let name = format!("repo-main/{name}");
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[124..136].copy_from_slice(format!("{:011o}\0", text.len()).as_bytes());
        header[156] = b'0';
        tar.extend_from_slice(&header);
        tar.extend_from_slice(text.as_bytes());
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    tar.resize(tar.len() + 1024, 0);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz, &tar).unwrap();
    gz.finish().unwrap()
}

async fn ask(pool: &PgPool, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    call(pool, method, &format!("{BASE}{path}"), ADMIN, body).await
}

async fn settled(pool: &PgPool, job: &str) -> Value {
    for _ in 0..100 {
        let (_, found) = ask(pool, "GET", &format!("/repositories/demo/jobs/{job}"), None).await;
        if !found["status"]["finished"].is_null() {
            return found;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the job did not end")
}

#[sqlx::test]
async fn a_repository_is_added_pulled_and_removed(pool: PgPool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/main.tar.gz", listener.local_addr().unwrap());
    let body = archive(&[("a.json", r#"{"uid":"from-git","title":"From Git"}"#)]);
    let host = axum::Router::new().fallback(move || std::future::ready(body.clone()));
    tokio::spawn(async move { axum::serve(listener, host).await });

    let spec = json!({ "title": "Demo", "type": "git", "git": { "url": url },
                       "sync": { "enabled": false, "target": "folder" }, "workflows": [] });
    let new = json!({ "metadata": { "name": "demo" }, "spec": spec, "secure": { "token": { "create": "s3cret" } } });
    let (status, tried) = ask(&pool, "POST", "/repositories/new/test", Some(new.clone())).await;
    assert!(status == 200 && tried["success"] == true, "{tried}");
    let (status, made) = ask(&pool, "POST", "/repositories", Some(new.clone())).await;
    assert_eq!(status, 200, "{made}");
    assert!(!made.to_string().contains("s3cret"), "{made}");
    assert_eq!(ask(&pool, "POST", "/repositories", Some(new)).await.0, 409);

    let (_, job) = ask(
        &pool,
        "POST",
        "/repositories/demo/jobs",
        Some(json!({ "action": "pull" })),
    )
    .await;
    let uid = job["metadata"]["uid"].as_str().unwrap_or_else(|| panic!("{job}"));
    let done = settled(&pool, uid).await;
    assert_eq!(done["status"]["state"], "success", "{done}");
    let found = call(&pool, "GET", "/api/dashboards/uid/from-git", ADMIN, None).await.1;
    assert_eq!(found["meta"]["folderUid"], "demo", "{found}");

    let (_, listed) = ask(&pool, "GET", "/repositories?fieldSelector=metadata.name%3Ddemo", None).await;
    assert_eq!(listed["items"][0]["status"]["sync"]["state"], "success", "{listed}");
    let (_, settings) = ask(&pool, "GET", "/settings", None).await;
    assert_eq!(settings["items"][0]["name"], "demo", "{settings}");
    let (_, shown) = ask(&pool, "GET", "/repositories/demo/files/a.json", None).await;
    assert_eq!(shown["resource"]["dryRun"]["spec"]["uid"], "from-git", "{shown}");
    let (_, files) = ask(&pool, "GET", "/repositories/demo/files/", None).await;
    assert_eq!(files["items"][0]["path"], "a.json", "{files}");
    // An archive with no workflow takes no change.
    let save = json!({ "uid": "from-git", "title": "Changed" });
    assert_eq!(
        ask(&pool, "PUT", "/repositories/demo/files/a.json", Some(save)).await.0,
        403
    );
    let path = "/apis/dashboard.grafana.app/v1/namespaces/default/dashboards/from-git";
    let board = call(&pool, "GET", path, ADMIN, None).await.1;
    assert_eq!(
        board["metadata"]["annotations"]["grafana.app/managerId"], "demo",
        "{board}"
    );
    assert_eq!(
        board["metadata"]["annotations"]["grafana.app/sourcePath"], "a.json",
        "{board}"
    );
    let (_, stats) = ask(&pool, "GET", "/stats", None).await;
    assert_eq!(stats["managed"][0]["stats"][0]["count"], 1, "{stats}");

    let viewer = call(&pool, "GET", &format!("{BASE}/repositories"), None, None).await;
    assert_eq!(viewer.0, 401);
    assert_eq!(ask(&pool, "DELETE", "/repositories/demo", None).await.0, 200);
    let gone = call(&pool, "GET", "/api/dashboards/uid/from-git", ADMIN, None).await;
    assert_eq!(gone.0, 404);
}

#[sqlx::test]
async fn a_github_app_connection_lists_its_repositories(pool: PgPool) {
    use rsa::pkcs8::{EncodePrivateKey as _, LineEnding};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let host = axum::Router::new()
        .route(
            "/api/v3/app/installations/7/access_tokens",
            axum::routing::post(async || (axum::http::StatusCode::CREATED, r#"{"token":"short"}"#)),
        )
        .route(
            "/api/v3/installation/repositories",
            axum::routing::get(
                async || r#"{"repositories":[{"name":"boards","owner":{"login":"team"},"html_url":"u"}]}"#,
            ),
        );
    tokio::spawn(async move { axum::serve(listener, host).await });

    let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
    let pem = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pem.as_bytes());
    let new = json!({ "metadata": { "name": "app" },
                      "spec": { "title": "App", "type": "github", "url": url,
                                "github": { "appID": "1", "installationID": "7" } },
                      "secure": { "privateKey": { "create": pem } } });
    let (status, _) = ask(&pool, "POST", "/connections?dryRun=All", Some(new.clone())).await;
    assert_eq!(status, 200);
    let (status, made) = ask(&pool, "POST", "/connections", Some(new)).await;
    assert_eq!(status, 200, "{made}");
    assert!(!made.to_string().contains("PRIVATE"), "{made}");
    assert_eq!(made["status"]["conditions"][0]["status"], "True", "{made}");
    let (status, found) = ask(&pool, "GET", "/connections/app/repositories", None).await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(found["items"][0]["owner"], "team", "{found}");
    assert_eq!(ask(&pool, "DELETE", "/connections/app", None).await.0, 200);
    assert_eq!(ask(&pool, "GET", "/connections/app", None).await.0, 404);
}

#[sqlx::test]
async fn a_push_writes_the_dashboards_no_repository_holds(pool: PgPool) {
    let board = json!({ "dashboard": { "uid": "mine", "title": "Mine" } });
    assert_eq!(
        call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(board)).await.0,
        200
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/main.tar.gz", listener.local_addr().unwrap());
    let body = archive(&[("a.json", r#"{"uid":"a","title":"A"}"#)]);
    let host = axum::Router::new().fallback(move || std::future::ready(body.clone()));
    tokio::spawn(async move { axum::serve(listener, host).await });
    let spec = json!({ "title": "Demo", "type": "git", "git": { "url": url },
                       "sync": { "enabled": false, "target": "folderless" }, "workflows": ["write"] });
    let new = json!({ "metadata": { "name": "demo" }, "spec": spec });
    assert_eq!(ask(&pool, "POST", "/repositories", Some(new)).await.0, 200);

    // An archive takes no writes, which the job says.
    let (_, job) = ask(
        &pool,
        "POST",
        "/repositories/demo/jobs",
        Some(json!({ "action": "push", "push": {} })),
    )
    .await;
    let uid = job["metadata"]["uid"].as_str().unwrap_or_else(|| panic!("{job}"));
    let done = settled(&pool, uid).await;
    assert_eq!(done["status"]["state"], "error", "{done}");
    assert!(
        done["status"]["message"].as_str().unwrap().starts_with("mine:"),
        "{done}"
    );
}

#[sqlx::test]
async fn directories_become_folders_and_a_saved_file_shows_at_once(pool: PgPool) {
    let root = std::env::temp_dir().join(format!("zenith-provisioning-{}", std::process::id()));
    let folder = root.join("repositories/boards/team");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("_folder.json"),
        r#"{"metadata":{"name":"team-uid"},"spec":{"title":"Team"}}"#,
    )
    .unwrap();
    std::fs::write(folder.join("a.json"), r#"{"uid":"a","title":"A"}"#).unwrap();
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('paths.provisioning', $1)")
        .bind(root.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let spec = json!({ "title": "Demo", "type": "local", "local": { "path": "boards" },
                       "sync": { "enabled": false, "target": "folder" }, "workflows": ["write"] });
    let new = json!({ "metadata": { "name": "demo" }, "spec": spec });
    let (status, made) = ask(&pool, "POST", "/repositories", Some(new)).await;
    assert_eq!(status, 200, "{made}");
    let save = json!({ "uid": "b", "title": "B" });
    let (status, saved) = ask(&pool, "POST", "/repositories/demo/files/team/b.json", Some(save)).await;
    assert_eq!(status, 200, "{saved}");
    for uid in ["a", "b"] {
        let found = call(&pool, "GET", &format!("/api/dashboards/uid/{uid}"), ADMIN, None)
            .await
            .1;
        assert_eq!(found["meta"]["folderUid"], "team-uid", "{found}");
    }
    let found = call(&pool, "GET", "/api/folders/team-uid", ADMIN, None).await.1;
    assert_eq!(found["title"], "Team", "{found}");
    assert_eq!(found["parentUid"], "demo", "{found}");

    let title = json!({ "title": "New one", "type": "folder" });
    let (status, made) = ask(&pool, "POST", "/repositories/demo/files/fresh/", Some(title)).await;
    assert_eq!(status, 200, "{made}");
    assert!(folder.parent().unwrap().join("fresh/_folder.json").exists());

    assert_eq!(
        ask(&pool, "DELETE", "/repositories/demo/files/team/b.json", None)
            .await
            .0,
        200
    );
    let gone = call(&pool, "GET", "/api/dashboards/uid/b", ADMIN, None).await;
    assert_eq!(gone.0, 404);
    std::fs::remove_dir_all(root).unwrap();
}

/// A GitHub with one repository, whose `side` branch names the dashboard differently.
async fn github() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use axum::response::IntoResponse as _;
    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = calls.clone();
    let tarball = |title: &str| {
        archive(&[
            (
                "boards/README.md",
                "# Boards\n\n[Team](team/README.md)\n\n```mermaid\ngraph TD; a-->b\n```\n",
            ),
            (
                "boards/team/_folder.json",
                r#"{"metadata":{"name":"hub-team"},"spec":{"title":"Team"}}"#,
            ),
            ("boards/team/README.md", "# Team\n"),
            ("boards/team/a.json", &format!(r#"{{"uid":"hub-a","title":"{title}"}}"#)),
        ])
    };
    let (main, side) = (tarball("Main"), tarball("Side"));
    let api = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let (seen, main, side) = (seen.clone(), main.clone(), side.clone());
        async move {
            let (method, path) = (request.method().to_string(), request.uri().path().to_owned());
            seen.lock().unwrap().push(format!("{method} {path}"));
            let reply = |value: Value| axum::Json(value).into_response();
            match path.rsplit_once("/repos/o/r/").map(|(_, rest)| rest) {
                Some("tarball/main") => main.into_response(),
                Some("tarball/side") => side.into_response(),
                Some("git/ref/heads/main") => reply(json!({ "object": { "sha": "abc" } })),
                Some("git/refs") => reply(json!({})),
                Some("rules/branches/main") => reply(json!([{ "type": "pull_request" }])),
                Some("pulls") => reply(json!({ "html_url": "https://hub/pr/7" })),
                Some("commits") => reply(json!([{ "commit": {
                    "message": "First line\n\nMore", "author": { "name": "Ada", "date": "2026-01-02T03:04:05Z" } } }])),
                Some(rest) if rest.starts_with("contents/") => reply(json!({ "sha": "f1" })),
                _ => axum::http::StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/o/r", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api).await });
    (url, calls)
}

#[sqlx::test]
async fn a_github_repository_shows_documents_branches_history_and_deletes_by_pull_request(pool: PgPool) {
    let (url, calls) = github().await;
    let repository = |name: &str| {
        json!({ "metadata": { "name": name, "finalizers": ["cleanup"] }, "secure": { "token": { "create": "t" } },
                "spec": { "title": name, "type": "github", "workflows": ["write", "branch"],
                          "github": { "url": url, "branch": "main", "path": "boards" },
                          "sync": { "enabled": false, "target": "folder" } } })
    };
    // A branch that asks for pull requests takes no direct push, and only one is warned of.
    let mut body = repository("demo");
    let (_, tried) = ask(&pool, "POST", "/repositories/new/test", Some(body.clone())).await;
    assert_eq!(tried["errors"][0]["field"], "spec.github.branch", "{tried}");
    body["spec"]["workflows"] = json!(["branch"]);
    let (_, tried) = ask(&pool, "POST", "/repositories/new/test", Some(body)).await;
    assert_eq!(tried["success"], true, "{tried}");

    for name in ["demo", "second"] {
        let (status, made) = ask(&pool, "POST", "/repositories", Some(repository(name))).await;
        assert_eq!(status, 200, "{made}");
    }
    let (_, all) = ask(&pool, "GET", "/repositories", None).await;
    assert_eq!(all["items"].as_array().unwrap().len(), 2, "{all}");

    let pull = json!({ "action": "pull", "pull": {} });
    let (status, job) = ask(&pool, "POST", "/repositories/demo/jobs", Some(pull)).await;
    assert!(status < 300, "{job}");
    let done = settled(&pool, job["metadata"]["uid"].as_str().unwrap()).await;
    assert_eq!(done["status"]["state"], "success", "{done}");

    let (_, found) = ask(&pool, "GET", "/repositories/demo/files/README.md", None).await;
    assert!(
        found["resource"]["file"]["content"]
            .as_str()
            .unwrap()
            .contains("mermaid"),
        "{found}"
    );
    let (status, _) = ask(&pool, "GET", "/repositories/demo/files/team/README.md", None).await;
    assert_eq!(status, 200);

    // Listed resources name the files of the file list, so the page sees them in step.
    let (_, files) = ask(&pool, "GET", "/repositories/demo/files/", None).await;
    let (_, resources) = ask(&pool, "GET", "/repositories/demo/resources", None).await;
    let of = |list: &Value, path: &str| {
        let items = list["items"].as_array().unwrap();
        items
            .iter()
            .find(|item| item["path"] == path)
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(
        of(&resources, "team/a.json")["hash"],
        of(&files, "team/a.json")["hash"],
        "{resources}"
    );
    assert_eq!(of(&resources, "team")["name"], "hub-team", "{resources}");
    assert_eq!(
        of(&resources, "team")["hash"],
        of(&files, "team/_folder.json")["hash"],
        "{resources}"
    );

    let one = "/apis/dashboard.grafana.app/v1/namespaces/default/dashboards/hub-a";
    let (_, board) = call(&pool, "GET", one, ADMIN, None).await;
    assert_eq!(
        board["metadata"]["annotations"]["grafana.app/sourcePath"], "team/a.json",
        "{board}"
    );

    let (_, preview) = ask(&pool, "GET", "/repositories/demo/files/team/a.json?ref=side", None).await;
    assert_eq!(preview["ref"], "side", "{preview}");
    assert_eq!(preview["resource"]["dryRun"]["spec"]["title"], "Side", "{preview}");

    // A branch is no way round the folder's list.
    let (status, team) = call(&pool, "POST", "/api/teams", ADMIN, Some(json!({ "name": "others" }))).await;
    assert_eq!(status, 200, "{team}");
    let others = json!({ "items": [{ "teamId": team["teamId"], "permission": 2 }] });
    let (status, set) = call(
        &pool,
        "POST",
        "/api/folders/hub-team/permissions",
        ADMIN,
        Some(others.clone()),
    )
    .await;
    assert_eq!(status, 200, "{set}");
    let (status, set) = call(&pool, "POST", "/api/folders/demo/permissions", ADMIN, Some(others)).await;
    assert_eq!(status, 200, "{set}");
    let branch = format!("{BASE}/repositories/demo/files/team/a.json?ref=side");
    assert_eq!(call(&pool, "GET", &branch, Some("user"), None).await.0, 403);

    let (_, history) = ask(&pool, "GET", "/repositories/demo/history/team/a.json", None).await;
    assert_eq!(history["items"][0]["message"], "First line", "{history}");
    assert_eq!(history["items"][0]["authors"][0]["name"], "Ada", "{history}");

    let (status, gone) = ask(&pool, "DELETE", "/repositories/demo/files/team/a.json?ref=drop", None).await;
    assert_eq!(status, 200, "{gone}");
    assert_eq!(gone["urls"]["newPullRequestURL"], "https://hub/pr/7", "{gone}");
    let sent = calls.lock().unwrap().join("\n");
    assert!(
        sent.contains("DELETE /api/v3/repos/o/r/contents/boards/team/a.json"),
        "{sent}"
    );
    assert_eq!(
        call(&pool, "GET", "/api/dashboards/uid/hub-a", ADMIN, None).await.0,
        200
    );

    assert_eq!(ask(&pool, "DELETE", "/repositories/demo", None).await.0, 200);
    assert_eq!(
        call(&pool, "GET", "/api/dashboards/uid/hub-a", ADMIN, None).await.0,
        200
    );
}

#[sqlx::test]
async fn folder_permissions_say_who_reads_and_writes_repository_files(pool: PgPool) {
    let root = std::env::temp_dir().join(format!("zenith-access-{}", std::process::id()));
    std::fs::create_dir_all(root.join("repositories/boards")).unwrap();
    std::fs::write(root.join("repositories/boards/a.json"), r#"{"uid":"a","title":"A"}"#).unwrap();
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('paths.provisioning', $1)")
        .bind(root.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let spec = json!({ "title": "Demo", "type": "local", "local": { "path": "boards" },
                       "sync": { "enabled": false, "target": "folder" }, "workflows": ["write"] });
    let new = json!({ "metadata": { "name": "demo" }, "spec": spec });
    assert_eq!(ask(&pool, "POST", "/repositories", Some(new)).await.0, 200);
    let save = json!({ "uid": "a", "title": "A" });
    assert_eq!(
        ask(&pool, "POST", "/repositories/demo/files/a.json", Some(save.clone()))
            .await
            .0,
        200
    );

    let file = format!("{BASE}/repositories/demo/files/a.json");
    let user =
        async |method: &str, path: &str, body: Option<Value>| call(&pool, method, path, Some("user"), body).await.0;
    // A Viewer reads the source of what they may view, and writes none of it.
    assert_eq!(user("GET", &file, None).await, 200);
    assert_eq!(user("PUT", &file, Some(save.clone())).await, 403);
    assert_eq!(user("GET", &format!("{BASE}/repositories"), None).await, 403);
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE account_id = (SELECT id FROM account WHERE email = 'user@example.com')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(user("PUT", &file, Some(save.clone())).await, 200);
    // Folder metadata stays with Admins, as it places dashboards.
    let metadata = format!("{BASE}/repositories/demo/files/_folder.json");
    assert_eq!(user("PUT", &metadata, Some(json!({ "uid": "x" }))).await, 403);

    // A list on the repository's folder closes its files to those it leaves out.
    let only_view = json!({ "items": [{ "role": "Editor", "permission": 1 }] });
    let (status, set) = call(&pool, "POST", "/api/folders/demo/permissions", ADMIN, Some(only_view)).await;
    assert_eq!(status, 200, "{set}");
    assert_eq!(user("GET", &file, None).await, 200);
    assert_eq!(user("PUT", &file, Some(save.clone())).await, 403);
    assert_eq!(user("DELETE", &file, None).await, 403);
    // Left out of the list altogether, an Editor neither reads nor writes, on any branch.
    let (status, team) = call(&pool, "POST", "/api/teams", ADMIN, Some(json!({ "name": "others" }))).await;
    assert_eq!(status, 200, "{team}");
    let others = json!({ "items": [{ "teamId": team["teamId"], "permission": 2 }] });
    let (status, set) = call(&pool, "POST", "/api/folders/demo/permissions", ADMIN, Some(others)).await;
    assert_eq!(status, 200, "{set}");
    let branch = format!("{file}?ref=drop");
    assert_eq!(user("GET", &file, None).await, 403);
    assert_eq!(
        user("GET", &format!("{BASE}/repositories/demo/history/a.json"), None).await,
        403
    );
    assert_eq!(user("PUT", &file, Some(save.clone())).await, 403);
    assert_eq!(user("PUT", &branch, Some(save.clone())).await, 403);
    assert_eq!(user("DELETE", &file, None).await, 403);
    assert_eq!(user("DELETE", &branch, None).await, 403);
    let (_, listed) = call(
        &pool,
        "GET",
        &format!("{BASE}/repositories/demo/files/"),
        Some("user"),
        None,
    )
    .await;
    assert_eq!(listed["items"], json!([]), "{listed}");
    assert!(root.join("repositories/boards/a.json").exists());

    let edit = json!({ "items": [{ "role": "Editor", "permission": 2 }] });
    let (status, set) = call(&pool, "POST", "/api/folders/demo/permissions", ADMIN, Some(edit)).await;
    assert_eq!(status, 200, "{set}");

    // Nor may a file take over a dashboard the writer may not edit.
    let (status, made) = call(
        &pool,
        "POST",
        "/api/dashboards/db",
        ADMIN,
        Some(json!({ "dashboard": { "uid": "closed", "title": "Closed" } })),
    )
    .await;
    assert_eq!(status, 200, "{made}");
    let (status, set) = call(
        &pool,
        "POST",
        "/api/dashboards/uid/closed/permissions",
        ADMIN,
        Some(json!({ "items": [{ "role": "Editor", "permission": 1 }] })),
    )
    .await;
    assert_eq!(status, 200, "{set}");
    let other = format!("{BASE}/repositories/demo/files/b.json");
    assert_eq!(
        user("POST", &other, Some(json!({ "uid": "closed", "title": "Taken" }))).await,
        403
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[sqlx::test]
async fn a_migration_keeps_the_folders_and_their_uids(pool: PgPool) {
    let root = std::env::temp_dir().join(format!("zenith-migrate-{}", std::process::id()));
    let boards = root.join("repositories/boards");
    std::fs::create_dir_all(&boards).unwrap();
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('paths.provisioning', $1)")
        .bind(root.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    for (uid, title, parent) in [
        ("outer", "Team / Ops", None),
        ("inner", "Disks", Some("outer")),
        // Cleaned for a directory, both are named like the others, up to the case.
        ("slash", "A/B", None),
        ("dash", "a-b", None),
    ] {
        let folder = json!({ "uid": uid, "title": title, "parentUid": parent });
        let (status, made) = call(&pool, "POST", "/api/folders", ADMIN, Some(folder)).await;
        assert_eq!(status, 200, "{made}");
    }
    let board = json!({ "dashboard": { "uid": "full", "title": "Full" }, "folderUid": "inner" });
    let (status, made) = call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(board)).await;
    assert_eq!(status, 200, "{made}");
    for (uid, folder) in [("in-slash", "slash"), ("in-dash", "dash")] {
        let board = json!({ "dashboard": { "uid": uid, "title": uid }, "folderUid": folder });
        let (status, made) = call(&pool, "POST", "/api/dashboards/db", ADMIN, Some(board)).await;
        assert_eq!(status, 200, "{made}");
    }

    let spec = json!({ "title": "Demo", "type": "local", "local": { "path": "boards" },
                       "sync": { "enabled": false, "target": "folderless" }, "workflows": ["write"] });
    let new = json!({ "metadata": { "name": "demo" }, "spec": spec });
    let (status, made) = ask(&pool, "POST", "/repositories", Some(new)).await;
    assert_eq!(status, 200, "{made}");
    let (status, job) = ask(
        &pool,
        "POST",
        "/repositories/demo/jobs",
        Some(json!({ "action": "migrate" })),
    )
    .await;
    assert!(status < 300, "{job}");
    let done = settled(&pool, job["metadata"]["uid"].as_str().unwrap()).await;
    assert_eq!(done["status"]["state"], "success", "{done}");

    let metadata = std::fs::read_to_string(boards.join("Team - Ops/Disks/_folder.json")).unwrap();
    assert!(metadata.contains("\"inner\""), "{metadata}");
    assert!(boards.join("Team - Ops/Disks/full.json").exists());
    let (_, found) = call(&pool, "GET", "/api/dashboards/uid/full", ADMIN, None).await;
    assert_eq!(found["meta"]["folderUid"], "inner", "{found}");
    let (_, inner) = call(&pool, "GET", "/api/folders/inner", ADMIN, None).await;
    assert_eq!(inner["parentUid"], "outer", "{inner}");
    assert_eq!(inner["title"], "Disks", "{inner}");
    for (uid, folder) in [("in-slash", "slash"), ("in-dash", "dash")] {
        let (_, found) = call(&pool, "GET", &format!("/api/dashboards/uid/{uid}"), ADMIN, None).await;
        assert_eq!(found["meta"]["folderUid"], folder, "{found}");
    }
    let mut directories: Vec<String> = std::fs::read_dir(&boards)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_lowercase())
        .collect();
    directories.sort();
    directories.dedup();
    assert_eq!(directories.len(), 3, "{directories:?}");
    std::fs::remove_dir_all(root).unwrap();
}

#[sqlx::test]
async fn a_path_with_empty_or_dot_parts_reaches_no_file(pool: PgPool) {
    let root = std::env::temp_dir().join(format!("zenith-dots-{}", std::process::id()));
    let inner = root.join("repositories/boards/a/b");
    std::fs::create_dir_all(&inner).unwrap();
    let kept = r#"{"uid":"x","title":"Kept"}"#;
    std::fs::write(inner.join("x.json"), kept).unwrap();
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('paths.provisioning', $1)")
        .bind(root.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let spec = json!({ "title": "Demo", "type": "local", "local": { "path": "boards" },
                       "sync": { "enabled": false, "target": "folder" }, "workflows": ["write"] });
    let new = json!({ "metadata": { "name": "demo" }, "spec": spec });
    assert_eq!(ask(&pool, "POST", "/repositories", Some(new)).await.0, 200);
    // The first call makes the account, which is then raised.
    let files = format!("{BASE}/repositories/demo/files/");
    call(&pool, "GET", &files, Some("user"), None).await;
    sqlx::query("UPDATE org_member SET role = 'Editor' WHERE account_id = (SELECT id FROM account WHERE email = 'user@example.com')")
        .execute(&pool)
        .await
        .unwrap();

    let save = json!({ "uid": "x", "title": "Taken" });
    for path in [
        "a/./b/x.json",
        "a//b/x.json",
        "a/%2E/b/x.json",
        "a/%2E%2E/a/b/x.json",
        "a%2F%2Fb/x.json",
        "a%2F.%2Fb%2Fx.json",
    ] {
        for who in [ADMIN, Some("user")] {
            for method in ["PUT", "DELETE"] {
                let body = (method == "PUT").then(|| save.clone());
                let (status, said) = call(&pool, method, &format!("{files}{path}"), who, body).await;
                assert!(
                    status == 400 || status == 403,
                    "{who:?} {method} {path}: {status} {said}"
                );
                assert_eq!(
                    std::fs::read_to_string(inner.join("x.json")).unwrap(),
                    kept,
                    "{method} {path}"
                );
            }
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// Pulls the repository `demo` and returns the ended job.
async fn pull(pool: &PgPool) -> Value {
    let action = json!({ "action": "pull" });
    let (_, job) = ask(pool, "POST", "/repositories/demo/jobs", Some(action)).await;
    let uid = job["metadata"]["uid"].as_str().unwrap_or_else(|| panic!("{job}"));
    settled(pool, uid).await
}

#[sqlx::test]
async fn later_pulls_follow_the_files_and_settings_can_change(pool: PgPool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/main.tar.gz", listener.local_addr().unwrap());
    let body = std::sync::Arc::new(std::sync::Mutex::new(archive(&[(
        "a.json",
        r#"{"uid":"from-git","title":"From Git"}"#,
    )])));
    let served = body.clone();
    let host = axum::Router::new().fallback(move || std::future::ready(served.lock().unwrap().clone()));
    tokio::spawn(async move { axum::serve(listener, host).await });
    let spec = json!({ "title": "Demo", "type": "git", "git": { "url": url },
                       "sync": { "enabled": false, "target": "folder" }, "workflows": [] });
    let mut new = json!({ "metadata": { "name": "demo" }, "spec": spec });
    assert_eq!(ask(&pool, "POST", "/repositories", Some(new.clone())).await.0, 200);
    let board = "/api/dashboards/uid/from-git";

    // A preview saves nothing.
    let (_, shown) = ask(&pool, "GET", "/repositories/demo/files/a.json", None).await;
    assert_eq!(shown["resource"]["dryRun"]["spec"]["title"], "From Git", "{shown}");
    assert_eq!(call(&pool, "GET", board, ADMIN, None).await.0, 404);

    // Reading the same file again makes no version.
    pull(&pool).await;
    let first = call(&pool, "GET", board, ADMIN, None).await.1;
    pull(&pool).await;
    let again = call(&pool, "GET", board, ADMIN, None).await.1;
    assert_eq!(first["dashboard"]["version"], again["dashboard"]["version"], "{again}");

    new["spec"]["sync"]["intervalSeconds"] = json!(600);
    let (status, changed) = ask(&pool, "PUT", "/repositories/demo", Some(new)).await;
    assert_eq!(status, 200, "{changed}");
    let (_, kept) = ask(&pool, "GET", "/repositories/demo", None).await;
    assert_eq!(kept["spec"]["sync"]["intervalSeconds"], 600, "{kept}");

    // A broken file could be any of them, so nothing goes.
    *body.lock().unwrap() = archive(&[("a.json", "{")]);
    pull(&pool).await;
    assert_eq!(call(&pool, "GET", board, ADMIN, None).await.0, 200);

    *body.lock().unwrap() = archive(&[]);
    pull(&pool).await;
    assert_eq!(call(&pool, "GET", board, ADMIN, None).await.0, 404);
}

#[sqlx::test]
async fn a_redirect_of_an_archive_is_not_followed(pool: PgPool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/main.tar.gz", listener.local_addr().unwrap());
    let host =
        axum::Router::new().fallback(|| async { axum::response::Redirect::temporary("http://10.0.0.1/main.tar.gz") });
    tokio::spawn(async move { axum::serve(listener, host).await });
    let spec = json!({ "title": "Demo", "type": "git", "git": { "url": url },
                       "sync": { "enabled": false, "target": "folder" }, "workflows": [] });
    let new = json!({ "metadata": { "name": "demo" }, "spec": spec });
    assert_eq!(ask(&pool, "POST", "/repositories", Some(new)).await.0, 200);
    let done = pull(&pool).await;
    assert!(done.to_string().contains("answered 307"), "{done}");
}

#[sqlx::test]
async fn a_file_of_a_local_repository_is_edited(pool: PgPool) {
    let root = std::env::temp_dir().join(format!("zenith-edit-{}", std::process::id()));
    let folder = root.join("repositories/boards");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.json"), r#"{"uid":"a","title":"A"}"#).unwrap();
    sqlx::query("INSERT INTO server_setting (key, value) VALUES ('paths.provisioning', $1)")
        .bind(root.to_str().unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let spec = json!({ "title": "Demo", "type": "local", "local": { "path": "boards" },
                       "sync": { "enabled": false, "target": "folder" }, "workflows": ["write"] });
    let new = json!({ "metadata": { "name": "demo" }, "spec": spec });
    assert_eq!(ask(&pool, "POST", "/repositories", Some(new)).await.0, 200);
    pull(&pool).await;
    let edit = json!({ "uid": "a", "title": "Edited" });
    let (status, said) = ask(&pool, "PUT", "/repositories/demo/files/a.json", Some(edit)).await;
    assert_eq!(status, 200, "{said}");
    let found = call(&pool, "GET", "/api/dashboards/uid/a", ADMIN, None).await.1;
    assert_eq!(found["dashboard"]["title"], "Edited", "{found}");
    assert!(
        std::fs::read_to_string(folder.join("a.json"))
            .unwrap()
            .contains("Edited")
    );
    std::fs::remove_dir_all(root).unwrap();
}
