use std::io::{Cursor, Write as _};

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
    assert!(install(&pool, &no, "acme-clock-panel", &archive).await.is_err());
    assert!(install(&pool, &yes, "acme-other-panel", &archive).await.is_err());
    let done = install(&pool, &yes, "acme-clock-panel", &archive).await.unwrap();
    assert_eq!(done["signature"], "unsigned");
    // Again is an update.
    install(&pool, &yes, "acme-clock-panel", &archive).await.unwrap();
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM plugin")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(kept, 1);
}
