use std::io::{Cursor, Write as _};

use axum::http::{HeaderMap, header};

use pgp::{
    composed::{CleartextSignedMessage, KeyType, SecretKeyParamsBuilder, SignedSecretKey},
    crypto::ecc_curve::ECCCurve,
    types::Password,
};
use zip::write::SimpleFileOptions;

use super::*;

const PANEL: &str = r#"{"id":"acme-clock-panel","type":"panel","name":"Clock","info":{"version":"1.0.0"}}"#;

fn zipped(files: &[(&str, &str)]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, content) in files {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn key() -> SignedSecretKey {
    let mut rng = rand::thread_rng();
    let wanted = SecretKeyParamsBuilder::default()
        .key_type(KeyType::ECDSA(ECCCurve::P521))
        .can_sign(true)
        .primary_user_id("test".into())
        .build()
        .unwrap();
    let secret = wanted.generate(&mut rng).unwrap();
    secret.sign(&mut rng, &Password::empty()).unwrap()
}

/// A `MANIFEST.txt` for these files, as the signing tool writes it.
fn manifest(key: &SignedSecretKey, files: &[(&str, &str)], extra: Value) -> String {
    let hashes: serde_json::Map<String, Value> = files
        .iter()
        .map(|(name, content)| (name.to_string(), hex::encode(Sha256::digest(content)).into()))
        .collect();
    let mut body = json!({ "manifestVersion": "2.0.0", "signatureType": "community", "signedByOrg": "a",
        "signedByOrgName": "A", "plugin": "acme-clock-panel", "version": "1.0.0", "keyId": "test",
        "time": 1, "files": hashes });
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let text = serde_json::to_string_pretty(&body).unwrap();
    let signed = CleartextSignedMessage::sign(rand::thread_rng(), &text, &key.primary_key, &Password::empty());
    signed.unwrap().to_armored_string(Default::default()).unwrap()
}

fn policy(key: &SignedSecretKey, unsigned: &[&str]) -> Policy {
    Policy {
        enabled: true,
        unsigned: unsigned.iter().map(|id| id.to_string()).collect(),
        key: key.primary_key.public_key().clone(),
        key_id: "test".into(),
    }
}

#[test]
fn the_built_in_key_is_read_and_plugins_are_off_without_the_variable() {
    let off = Policy::from_env(|_| None);
    assert!(off.require_enabled().is_err() && off.unsigned.is_empty());
}

#[test]
fn what_leaves_the_folder_or_needs_a_program_is_refused() {
    let why = |files: &[(&str, &str)]| package::read(&zipped(files)).err().unwrap_or_default();
    assert_eq!(why(&[("plugin.json", PANEL)]), "");
    assert_eq!(why(&[("x/plugin.json", PANEL), ("x/module.js", "")]), "");
    assert!(why(&[("plugin.json", PANEL), ("../evil", "")]).contains("not a path inside"));
    assert!(why(&[("plugin.json", PANEL), ("/etc/passwd", "")]).contains("not a path inside"));
    assert!(why(&[("a/plugin.json", PANEL), ("b/module.js", "")]).contains("no plugin.json"));
    let backend = PANEL.replace(r#""name""#, r#""backend":true,"name""#);
    assert!(why(&[("plugin.json", &backend)]).contains("backend program"));
    let child = r#"{"id":"acme-inner-datasource","type":"datasource","executable":"gpx"}"#;
    assert!(why(&[("plugin.json", PANEL), ("inner/plugin.json", child)]).contains("backend program"));
    let odd = PANEL.replace("acme-clock-panel", "Clock");
    assert!(why(&[("plugin.json", &odd)]).contains("not a plugin id"));

    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file("plugin.json", SimpleFileOptions::default()).unwrap();
    zip.write_all(PANEL.as_bytes()).unwrap();
    zip.add_symlink("link", "/etc/passwd", SimpleFileOptions::default())
        .unwrap();
    let bytes = zip.finish().unwrap().into_inner();
    assert!(package::read(&bytes).err().unwrap().contains("symbolic link"));
}

#[test]
fn only_the_signed_files_of_this_plugin_pass() {
    let (key, other) = (key(), key());
    let files = [("plugin.json", PANEL), ("module.js", "define([])")];
    let signed = manifest(&key, &files, json!({}));
    let check = |files: &[(&str, &str)], manifest: &str, url: &str| {
        let mut all = files.to_vec();
        all.push(("MANIFEST.txt", manifest));
        let found = package::read(&zipped(&all)).unwrap();
        signature::check(&found, key.primary_key.public_key(), "test", url)
    };
    assert_eq!(check(&files, &signed, "").unwrap().as_deref(), Some("community"));

    let changed = [files[0], ("module.js", "steal()")];
    assert!(
        check(&changed, &signed, "")
            .unwrap_err()
            .contains("not the signed ones")
    );
    let extra = [files[0], files[1], ("more.js", "x")];
    assert!(check(&extra, &signed, "").unwrap_err().contains("not the signed ones"));
    let another = manifest(&key, &files, json!({ "plugin": "acme-other-panel" }));
    assert!(check(&files, &another, "").unwrap_err().contains("another plugin"));
    let forged = manifest(&other, &files, json!({}));
    assert!(check(&files, &forged, "").unwrap_err().contains("does not hold"));
    let edited = signed.replace("\"A\"", "\"B\"");
    assert!(check(&files, &edited, "").unwrap_err().contains("does not hold"));

    let private = manifest(
        &key,
        &files,
        json!({ "signatureType": "private", "rootUrls": ["https://zenith.example/"] }),
    );
    assert!(check(&files, &private, "https://zenith.example").is_ok());
    assert!(
        check(&files, &private, "https://other.example")
            .unwrap_err()
            .contains("another address")
    );
}

#[sqlx::test]
async fn an_unsigned_plugin_is_installed_only_when_named(pool: PgPool) {
    let key = key();
    let archive = zipped(&[("plugin.json", PANEL), ("module.js", "define([])")]);
    let (no, yes) = (policy(&key, &[]), policy(&key, &["acme-clock-panel"]));
    assert!(install(&pool, &no, Some("acme-clock-panel"), &archive).await.is_err());
    assert!(install(&pool, &yes, Some("acme-other-panel"), &archive).await.is_err());
    let done = install(&pool, &yes, Some("acme-clock-panel"), &archive).await.unwrap();
    assert_eq!(done["signature"], "unsigned");
    // Again is an update.
    install(&pool, &yes, Some("acme-clock-panel"), &archive).await.unwrap();
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM plugin")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, 1);
}

const APP: &str = r#"{"id":"acme-desk-app","type":"app","name":"Desk","info":{"logos":{"small":"img/a.svg"}},
    "routes":[{"path":"x","url":"https://x.example"}]}"#;
const INNER: &str = r#"{"id":"acme-inner-panel","type":"panel","name":"Inner","info":{"version":"1.0.0"}}"#;

#[sqlx::test]
async fn installed_files_and_settings_reach_the_frontend(pool: PgPool) {
    let key = key();
    let yes = policy(&key, &["acme-desk-app", "acme-inner-panel"]);
    let archive = zipped(&[
        ("desk/plugin.json", APP),
        ("desk/module.js", "define([])"),
        ("desk/img/a.svg", "<svg/>"),
        ("desk/page.html", "<p>"),
        ("desk/inner/plugin.json", INNER),
    ]);
    install(&pool, &yes, None, &archive).await.unwrap();
    // A plugin may not take the id of one inside another.
    let taken = zipped(&[("plugin.json", INNER)]);
    assert!(install(&pool, &yes, None, &taken).await.is_err());

    let org: i64 = sqlx::query_scalar("INSERT INTO org (name) VALUES ('plugins') RETURNING id")
        .fetch_one(&pool)
        .await
        .unwrap();
    let all = catalog::installed(&pool, &yes, org).await.unwrap();
    assert_eq!(all[0]["module"], "public/plugins/acme-desk-app/module.js");
    assert_eq!(
        all[0]["info"]["logos"]["small"],
        "public/plugins/acme-desk-app/img/a.svg"
    );
    assert_eq!(all[0]["loadingStrategy"], "script");
    assert_eq!(all[0]["enabled"], false);
    assert!(all[0].get("routes").is_none());
    assert_eq!(all[1]["baseUrl"], "public/plugins/acme-desk-app/inner");
    // Unsigned and no longer named: neither listed nor served.
    assert!(
        catalog::installed(&pool, &policy(&key, &[]), org)
            .await
            .unwrap()
            .is_empty()
    );

    let file = async |policy: &Policy, name: &str, tag: Option<&str>| {
        let mut asked = HeaderMap::new();
        if let Some(tag) = tag {
            asked.insert(header::IF_NONE_MATCH, tag.parse().unwrap());
        }
        files::file_of(&pool, policy, "acme-desk-app", name, &asked).await
    };
    let found = file(&yes, "module.js", None).await.unwrap();
    assert_eq!(found.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(found.headers()[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
    let tag = found.headers()[header::ETAG].to_str().unwrap().to_owned();
    assert_eq!(
        axum::body::to_bytes(found.into_body(), 100).await.unwrap(),
        "define([])"
    );
    assert_eq!(file(&yes, "module.js", Some(&tag)).await.unwrap().status(), 304);
    let drawing = file(&yes, "img/a.svg", None).await.unwrap();
    assert!(
        drawing.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .starts_with("sandbox")
    );
    let page = file(&yes, "page.html", None).await.unwrap();
    assert_eq!(page.headers()[header::CONTENT_DISPOSITION], "attachment");
    for gone in ["none.js", "../module.js"] {
        assert!(file(&yes, gone, None).await.is_err(), "{gone}");
    }
    assert!(file(&policy(&key, &[]), "module.js", None).await.is_err());

    let sealed = crate::data::Key::from_env();
    let chosen = serde_json::from_value(json!({ "enabled": true, "jsonData": { "a": 1 },
        "secureJsonData": { "token": "secret" } }))
    .unwrap();
    catalog::save::<crate::error::Error>(&pool, org, "acme-desk-app", &sealed, chosen)
        .await
        .unwrap();
    let kept = catalog::settings(&pool, &yes, org, "acme-desk-app", &sealed)
        .await
        .unwrap();
    assert_eq!((&kept["enabled"], &kept["jsonData"]["a"]), (&json!(true), &json!(1)));
    assert_eq!(kept["secureJsonFields"], json!({ "token": true }));
    assert!(!kept.to_string().contains("secret\""));
}

#[test]
fn plugin_files_are_routed_beside_the_frontend_files() {
    // The router refuses at once two routes it cannot tell apart.
    let _: axum::Router = axum::Router::new()
        .route("/public/{*file}", axum::routing::get(async || {}))
        .route("/public/plugins/{id}/{*file}", axum::routing::get(async || {}));
}

#[tokio::test]
async fn a_route_adds_the_secret_and_keeps_its_role() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let echo = axum::Router::new().fallback(async |uri: axum::http::Uri, asked: HeaderMap| {
        if uri.path() == "/api/away" {
            return (
                axum::http::StatusCode::FOUND,
                [(header::LOCATION, "/elsewhere")],
                String::new(),
            );
        }
        let token = asked.get("x-token").and_then(|v| v.to_str().ok()).unwrap_or_default();
        let cookie = asked.contains_key(header::COOKIE);
        (
            axum::http::StatusCode::OK,
            [(header::LOCATION, "")],
            format!("{uri} {token} {cookie}"),
        )
    });
    tokio::spawn(async move { axum::serve(listener, echo).await.unwrap() });
    let routes = json!([{ "path": "admin", "reqRole": "Admin", "url": "{{.JsonData.url}}" },
        { "path": "echo", "url": "{{ .JsonData.url }}/api",
          "headers": [{ "name": "x-token", "content": "{{.SecureJsonData.token}}" }],
          "urlParams": [{ "name": "k", "content": "v" }] }]);
    let values = proxy::values(
        String::new(),
        json!({ "url": url }),
        [("token".to_owned(), "s3cret".to_owned())].into(),
    );
    let get = axum::http::Method::GET;
    let found = |routes: &Value, path: &'static str| {
        proxy::matching(routes, &get, path)
            .unwrap()
            .map(|(r, rest)| (r["path"].clone(), rest))
    };
    assert_eq!(found(&routes, "echoes"), None);
    let guarded = json!([{ "path": "admin", "reqRole": "Admin" }, { "path": "" }]);
    // Every spelling the other side reads as /admin meets the route that guards it.
    for path in ["admin/x", "%61dmin/x", "%61%64min/x", "admin%2fx", "admin%2Fx"] {
        assert_eq!(found(&guarded, path), Some((json!("admin"), "x")), "{path}");
    }
    assert_eq!(found(&guarded, "admin/a%2fb%20"), Some((json!("admin"), "a%2fb%20")));
    // Encoded twice stays a name of its own.
    assert_eq!(found(&guarded, "%2561dmin"), Some((json!(""), "%2561dmin")));
    for path in ["/admin", "%2fadmin", "a//admin", "a%2f/b", "admin%5cx"] {
        assert!(proxy::matching(&guarded, &get, path).is_err(), "{path}");
    }
    let (route, _) = proxy::matching(&routes, &get, "admin/x").unwrap().unwrap();
    assert!(proxy::permit(route, "Editor", &|_| true).is_err());
    assert!(proxy::permit(route, "Admin", &|_| true).is_ok());
    let ask = async |path: &str| {
        let (route, rest) = proxy::matching(&routes, &get, path).unwrap().unwrap();
        let mut asked = HeaderMap::new();
        asked.insert(header::COOKIE, "session=1".parse().unwrap());
        proxy::through(
            route,
            rest,
            Some("q=1"),
            &values,
            get.clone(),
            &asked,
            Default::default(),
        )
        .await
        .unwrap()
    };
    let found = ask("echo/a/b").await;
    assert_eq!(found.headers()[header::CONTENT_SECURITY_POLICY], "sandbox");
    let body = axum::body::to_bytes(found.into_body(), 1000).await.unwrap();
    assert_eq!(body, "/api/a/b?q=1&k=v s3cret false");
    assert_eq!(ask("echo/away").await.status(), 502);
}

#[sqlx::test]
async fn a_provisioning_file_turns_an_installed_app_on(pool: PgPool) {
    let key = key();
    let yes = policy(&key, &["acme-desk-app"]);
    let org: i64 = sqlx::query_scalar("INSERT INTO org (name) VALUES ('provisioned') RETURNING id")
        .fetch_one(&pool)
        .await
        .unwrap();
    let entry = json!({ "type": "acme-desk-app", "org_name": "provisioned",
        "jsonData": { "a": 1 }, "secureJsonData": { "token": "t" } });
    // Not installed yet.
    assert!(catalog::provision(&pool, &yes, &entry).await.is_err());
    let archive = zipped(&[("plugin.json", APP), ("module.js", "define([])")]);
    install(&pool, &yes, None, &archive).await.unwrap();
    catalog::provision(&pool, &yes, &entry).await.unwrap();
    let sealed = crate::data::Key::from_env();
    let (enabled, data, secrets) = catalog::stored(&pool, org, "acme-desk-app", &sealed).await.unwrap();
    assert_eq!((enabled, &data["a"], secrets["token"].as_str()), (true, &json!(1), "t"));
}

#[sqlx::test]
async fn a_provisioning_entry_says_what_is_wrong_with_it(pool: PgPool) {
    let key = key();
    let yes = policy(&key, &["acme-desk-app"]);
    let archive = zipped(&[("plugin.json", APP), ("module.js", "define([])")]);
    install(&pool, &yes, None, &archive).await.unwrap();
    let said = async |entry: Value| catalog::provision(&pool, &yes, &entry).await.unwrap_err().to_string();
    // A secret that is not text is named, not dropped, and its value is not repeated.
    let wrong = said(json!({ "type": "acme-desk-app", "secureJsonData": { "token": 918273 } })).await;
    assert!(
        wrong.contains("acme-desk-app") && wrong.contains("secureJsonData.token"),
        "{wrong}"
    );
    assert!(!wrong.contains("918273"), "{wrong}");
    for field in ["jsonData", "secureJsonData"] {
        let wrong = said(json!({ "type": "acme-desk-app", field: "918273" })).await;
        assert!(wrong.contains(field) && !wrong.contains("918273"), "{wrong}");
    }
    // The cause is passed on rather than guessed.
    let wrong = said(json!({ "type": "acme-desk-app", "org_id": 999 })).await;
    assert!(
        wrong.contains("plugin_setting") && !wrong.contains("installed?"),
        "{wrong}"
    );
    let wrong = said(json!({ "type": "acme-none-app" })).await;
    assert!(wrong.contains("Plugin not installed"), "{wrong}");
}
