//! Grafana's plugin signature: `MANIFEST.txt`, a clear signed list of every file's hash.
//! Follows references/grafana/pkg/plugins/manager/signature/manifest.go. The public key in
//! grafana.asc is the one of references/grafana/pkg/plugins/manager/signature/statickey.
//! Dependencies: pgp. Main function: check. Side effects: None.

use pgp::{
    composed::{CleartextSignedMessage, Deserializable as _, SignedPublicKey},
    packet::PublicKey,
};
use serde_json::Value;

use super::package::Package;

pub const GRAFANA_KEY_ID: &str = "7e4d0c6a708866e7";

pub fn grafana_key() -> PublicKey {
    let (key, _) = SignedPublicKey::from_string(include_str!("grafana.asc")).expect("the built in key is read");
    key.primary_key
}

/// The type the plugin is signed as, nothing when it is not signed. A signature that does not
/// hold, or files other than the signed ones, are an error.
pub fn check(package: &Package, key: &PublicKey, key_id: &str, app_url: &str) -> Result<Option<String>, String> {
    let Some(manifest) = &package.manifest else {
        return Ok(None);
    };
    let text = std::str::from_utf8(manifest).map_err(|_| "MANIFEST.txt is not text")?;
    let (message, _) = CleartextSignedMessage::from_string(text).map_err(|_| "MANIFEST.txt is not signed text")?;
    message
        .verify(key)
        .map_err(|_| "the signature of MANIFEST.txt does not hold")?;
    let signed: Value = serde_json::from_str(&message.signed_text()).map_err(|_| "MANIFEST.txt holds no JSON")?;
    let field = |name: &str| {
        let value = signed[name].as_str().filter(|value| !value.is_empty());
        value.ok_or_else(|| format!("MANIFEST.txt has no {name}"))
    };
    if !field("manifestVersion")?.starts_with("2.") {
        return Err("MANIFEST.txt is of an old form".into());
    }
    if field("keyId")? != key_id {
        return Err("MANIFEST.txt is signed with an unknown key".into());
    }
    field("signedByOrg")?;
    field("signedByOrgName")?;
    let kind = field("signatureType")?;
    if !matches!(
        kind,
        "grafana" | "commercial" | "community" | "private" | "private-glob"
    ) {
        return Err(format!("{kind} is not a type of signature"));
    }
    if field("plugin")? != package.id || field("version")? != package.version {
        return Err("MANIFEST.txt is of another plugin or version".into());
    }
    let roots: Vec<&str> = signed["rootUrls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !roots.is_empty()
        && !roots
            .iter()
            .any(|root| same_root(root, app_url, kind == "private-glob"))
    {
        return Err("the plugin is signed for another address, see server.root_url".into());
    }
    let files = signed["files"].as_object().ok_or("MANIFEST.txt lists no files")?;
    let listed = files.len() == package.hashes.len()
        && package
            .hashes
            .iter()
            .all(|(name, hash)| files.get(name).and_then(Value::as_str) == Some(hash));
    if !listed {
        return Err("the files are not the signed ones".into());
    }
    Ok(Some(kind.to_owned()))
}

fn same_root(spec: &str, app_url: &str, glob: bool) -> bool {
    let parts = |url: &str| {
        let url = reqwest::Url::parse(url).ok()?;
        let path = url.path().trim_end_matches('/').to_owned();
        Some((
            url.scheme().to_owned(),
            url.host_str()?.to_owned(),
            url.port_or_known_default(),
            path,
        ))
    };
    if parts(spec).is_some() && parts(spec) == parts(app_url) {
        return true;
    }
    // `**` is anything, `*` and `?` stay within one part of the address.
    let pattern = regex::escape(spec)
        .replace(r"\*\*", ".*")
        .replace(r"\*", "[^/.]*")
        .replace(r"\?", "[^/.]");
    glob && regex::Regex::new(&format!("^{pattern}$")).is_ok_and(|pattern| pattern.is_match(app_url))
}
