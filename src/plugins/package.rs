//! What a plugin ZIP holds, and what about it is refused.
//! Dependencies: zip. Main function: read. Side effects: None.

use std::{
    collections::BTreeMap,
    io::{Cursor, Read as _},
};

use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// The largest ZIP taken.
pub const ARCHIVE: usize = 50 << 20;
/// The largest single file, unpacked.
pub(super) const FILE: u64 = 20 << 20;
/// All files together, unpacked.
const UNPACKED: u64 = 200 << 20;
const FILES: usize = 5000;

pub struct Package {
    pub id: String,
    pub version: String,
    pub kind: String,
    /// `plugin.json`.
    pub meta: Value,
    /// The plugins inside this one: their folder and `plugin.json`.
    pub children: Vec<(String, Value)>,
    /// The SHA-256 of every file, by its path below the plugin's folder.
    pub hashes: BTreeMap<String, String>,
    pub manifest: Option<Vec<u8>>,
}

/// Grafana's form of an id: `org-app`, `org-name-panel` and the like, ending in the type.
fn well_formed(id: &str, kind: &str) -> bool {
    let parts: Vec<&str> = id.split('-').collect();
    (2..=3).contains(&parts.len())
        && parts.last() == Some(&kind)
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

/// A relative path of plain names, with nothing that could leave the folder.
pub fn inside(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', ':', '\0'])
        && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// How many entries the end of the archive says it has. The reader keeps one of two entries with
/// the same name, so fewer entries read than listed means a name is there twice.
fn listed(bytes: &[u8]) -> Option<usize> {
    let at = bytes.windows(4).rposition(|window| window == b"PK\x05\x06")?;
    let count = bytes.get(at + 10..at + 12)?;
    Some(u16::from_le_bytes([count[0], count[1]]).into())
}

/// The type of one `plugin.json`, refused when it needs more than the browser.
fn kind_of(meta: &Value) -> Result<(String, String), String> {
    let id = meta["id"].as_str().ok_or("plugin.json has no id")?;
    let kind = meta["type"].as_str().ok_or("plugin.json has no type")?;
    let program = meta["backend"] == true || meta["executable"].as_str().is_some_and(|name| !name.is_empty());
    if program || matches!(kind, "renderer" | "secretsmanager") {
        return Err(format!("{id} has a backend program, which Zenith cannot run"));
    }
    if !matches!(kind, "panel" | "app" | "datasource") {
        return Err(format!(
            "{id} is a {kind}, only panels, apps and data sources can be installed"
        ));
    }
    if !well_formed(id, kind) {
        return Err(format!("{id} is not a plugin id"));
    }
    Ok((id.to_owned(), kind.to_owned()))
}

fn json(text: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(text).map_err(|_| "a plugin.json is not JSON".to_owned())
}

pub fn read(bytes: &[u8]) -> Result<Package, String> {
    let broken = |_| "not a ZIP archive that can be read".to_owned();
    if bytes.len() > ARCHIVE {
        return Err("the archive is too large".into());
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(broken)?;
    if archive.len() > FILES {
        return Err("the archive has too many files".into());
    }
    if listed(bytes) != Some(archive.len()) {
        return Err("a name is in the archive twice".into());
    }
    let mut files = BTreeMap::new();
    let mut total = 0;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(broken)?;
        let name = file.name().to_owned();
        if file.unix_mode().is_some_and(|mode| mode & 0o170_000 == 0o120_000) {
            return Err(format!("{name} is a symbolic link"));
        }
        if !inside(name.strip_suffix('/').unwrap_or(&name)) {
            return Err(format!("{name} is not a path inside the plugin"));
        }
        if file.is_dir() {
            continue;
        }
        // What the header says about the size is not believed.
        let mut content = Vec::new();
        (&mut file)
            .take(FILE + 1)
            .read_to_end(&mut content)
            .map_err(|_| format!("{name} cannot be unpacked"))?;
        total += content.len() as u64;
        if content.len() as u64 > FILE || total > UNPACKED {
            return Err("the unpacked plugin is too large".into());
        }
        let keep = name.ends_with("plugin.json") || name.ends_with("MANIFEST.txt");
        let hash = hex::encode(Sha256::digest(&content));
        files.insert(name, (hash, keep.then_some(content)));
    }
    // The files are at the top, or all in one folder.
    let root = if files.contains_key("plugin.json") {
        String::new()
    } else {
        let first = files.keys().next().and_then(|name| name.split_once('/'));
        let root = first.map(|(folder, _)| format!("{folder}/")).unwrap_or_default();
        if root.is_empty() || !files.keys().all(|name| name.starts_with(&root)) {
            return Err("there is no plugin.json at the top of the plugin".into());
        }
        root
    };
    let mut hashes = BTreeMap::new();
    let (mut meta, mut manifest, mut children) = (None, None, Vec::new());
    for (name, (hash, content)) in files {
        let name = name[root.len()..].to_owned();
        match (name.as_str(), content) {
            ("plugin.json", Some(content)) => meta = Some(json(&content)?),
            ("MANIFEST.txt", content) => {
                manifest = content;
                continue;
            }
            (_, Some(content)) if name.ends_with("/plugin.json") => {
                let meta = json(&content)?;
                kind_of(&meta)?;
                children.push((name.trim_end_matches("/plugin.json").to_owned(), meta));
            }
            _ => {}
        }
        hashes.insert(name, hash);
    }
    let meta = meta.ok_or("there is no plugin.json at the top of the plugin")?;
    let (id, kind) = kind_of(&meta)?;
    let version = meta["info"]["version"].as_str().unwrap_or_default().to_owned();
    Ok(Package {
        id,
        version,
        kind,
        meta,
        children,
        hashes,
        manifest,
    })
}
