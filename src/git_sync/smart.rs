//! The plain git protocol over smart HTTP, so that any Git host can be read and written. Only what
//! is needed: the refs, one commit with its files (depth 1), and a push of one new commit. A small
//! client of its own, because `gix` with its HTTP transport adds dozens of crates to the binary.
//! Dependencies: data (guarded HTTP client), flate2, sha1.
//! Main functions: files, push. Side effects: push writes a commit to the repository.

use crate::data::egress::Outgoing as _;
use std::{
    collections::{BTreeMap, HashMap},
    io::{Read as _, Write as _},
};

use flate2::{Compression, bufread::ZlibDecoder, write::ZlibEncoder};
use sha1::{Digest as _, Sha1};

use super::{Limits, MAX_ARCHIVE, MAX_UNPACKED};
use crate::data::http;

type Id = [u8; 20];

const COMMIT: u8 = 1;
const TREE: u8 = 2;
const BLOB: u8 = 3;
const TAG: u8 = 4;
/// Tree entries looked at, so that a tree naming itself over and over ends.
const MAX_ENTRIES: usize = 100_000;

const DAMAGED: &str = "The repository host sent something damaged";

pub(super) struct Remote<'a> {
    pub url: &'a str,
    /// Empty, a token, or `user:password`.
    pub token: &'a str,
}

impl Remote<'_> {
    async fn ask(&self, path: &str, body: Option<(&str, Vec<u8>)>) -> Result<Vec<u8>, String> {
        let url = format!("{}/{path}", self.url.trim_end_matches('/'));
        let client = http::guarded_client(&url).await?;
        let mut request = match body {
            Some((service, body)) => client
                .post(&url)
                .header("content-type", format!("application/x-{service}-request"))
                .body(body),
            None => client.get(&url),
        };
        if !self.token.is_empty() {
            let (user, password) = self.token.split_once(':').unwrap_or(("git", self.token));
            request = request.basic_auth(user, Some(password));
        }
        // The address may hold a secret, so errors never repeat it.
        let mut response = request
            .send_cleaned()
            .await
            .map_err(|_| "The repository host was not reached")?;
        if !response.status().is_success() {
            return Err(format!("The repository host answered {}", response.status().as_u16()));
        }
        let mut found = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "The download broke off")? {
            if found.len() + chunk.len() > MAX_ARCHIVE {
                return Err("The repository is larger than 20 MB".into());
            }
            found.extend_from_slice(&chunk);
        }
        Ok(found)
    }

    /// The branches of the repository and what the server can do, for `service`.
    async fn refs(&self, service: &str) -> Result<(HashMap<String, Id>, String), String> {
        let body = self.ask(&format!("info/refs?service={service}"), None).await?;
        let (mut refs, mut can) = (HashMap::new(), String::new());
        for line in packets(&body)? {
            let (line, capabilities) = match line.iter().position(|b| *b == 0) {
                Some(end) => (&line[..end], &line[end + 1..]),
                None => (line, &[][..]),
            };
            if !capabilities.is_empty() {
                can = String::from_utf8_lossy(capabilities).trim().to_owned();
            }
            let line = String::from_utf8_lossy(line);
            if let Some((id, name)) = line.trim().split_once(' ')
                && let Some(id) = parse_id(id)
            {
                refs.insert(name.to_owned(), id);
            }
        }
        Ok((refs, can))
    }

    /// The names of the branches.
    pub(super) async fn branches(&self) -> Result<Vec<String>, String> {
        let (refs, _) = self.refs("git-upload-pack").await?;
        let mut found: Vec<String> = refs
            .keys()
            .filter_map(|name| name.strip_prefix("refs/heads/").map(str::to_owned))
            .collect();
        found.sort();
        Ok(found)
    }

    /// The objects of one commit, without its history when the server can leave it out.
    async fn fetch(&self, want: Id, can: &str) -> Result<Objects, String> {
        let shallow = can.split(' ').any(|c| c == "shallow");
        let first = format!("want {} side-band-64k ofs-delta agent=zenith\n", hex::encode(want));
        let mut body = packet(first.as_bytes());
        if shallow {
            body.extend(packet(b"deepen 1\n"));
        }
        body.extend_from_slice(b"0000");
        body.extend(packet(b"done\n"));
        let answer = self.ask("git-upload-pack", Some(("git-upload-pack", body))).await?;
        let mut pack = Vec::new();
        for line in packets(&answer)? {
            match line.split_first() {
                Some((1, data)) => pack.extend_from_slice(data),
                Some((3, _)) => return Err("The repository host refused to send the files".into()),
                _ => {}
            }
        }
        unpack(&pack)
    }

    /// The commit of `branch`, and its objects.
    async fn head(&self, branch: &str) -> Result<(Id, Objects), String> {
        let (refs, can) = self.refs("git-upload-pack").await?;
        let id = *refs
            .get(&format!("refs/heads/{branch}"))
            .ok_or("The repository has no such branch")?;
        Ok((id, self.fetch(id, &can).await?))
    }
}

/// The lines of a pkt-line stream, flushes left out.
fn packets(mut stream: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut lines = Vec::new();
    while !stream.is_empty() {
        let length = stream
            .get(..4)
            .and_then(|head| std::str::from_utf8(head).ok())
            .and_then(|head| usize::from_str_radix(head, 16).ok())
            .ok_or(DAMAGED)?;
        if length < 4 {
            stream = &stream[4..];
            continue;
        }
        lines.push(stream.get(4..length).ok_or(DAMAGED)?);
        stream = &stream[length..];
    }
    Ok(lines)
}

fn packet(line: &[u8]) -> Vec<u8> {
    let mut packet = format!("{:04x}", line.len() + 4).into_bytes();
    packet.extend_from_slice(line);
    packet
}

fn parse_id(text: &str) -> Option<Id> {
    hex::decode(text).ok()?.try_into().ok()
}

fn name_of(kind: u8) -> &'static str {
    match kind {
        COMMIT => "commit",
        TREE => "tree",
        TAG => "tag",
        _ => "blob",
    }
}

fn id_of(kind: u8, data: &[u8]) -> Id {
    let mut hash = Sha1::new();
    hash.update(format!("{} {}\0", name_of(kind), data.len()));
    hash.update(data);
    hash.finalize().into()
}

#[derive(Default)]
struct Objects(HashMap<Id, (u8, Vec<u8>)>);

impl Objects {
    fn get(&self, id: &Id, kind: u8) -> Result<&[u8], String> {
        match self.0.get(id) {
            Some((found, data)) if *found == kind => Ok(data),
            _ => Err(DAMAGED.into()),
        }
    }

    fn tree_of(&self, commit: &Id) -> Result<Id, String> {
        let text = String::from_utf8_lossy(self.get(commit, COMMIT)?);
        let tree = text.lines().next().and_then(|line| line.strip_prefix("tree "));
        tree.and_then(parse_id).ok_or_else(|| DAMAGED.into())
    }
}

/// One byte of the pack, moving past it.
fn byte(data: &[u8], at: &mut usize) -> Result<u8, String> {
    let found = *data.get(*at).ok_or(DAMAGED)?;
    *at += 1;
    Ok(found)
}

/// A size written seven bits at a time, the low bits first.
fn size(data: &[u8], at: &mut usize) -> Result<usize, String> {
    let (mut found, mut shift) = (0_usize, 0);
    loop {
        let next = byte(data, at)?;
        found |= usize::from(next & 0x7f).checked_shl(shift).ok_or(DAMAGED)?;
        if next & 0x80 == 0 {
            return Ok(found);
        }
        shift += 7;
    }
}

/// Rebuilds an object from its base and the copy and insert instructions of a delta.
fn apply(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, String> {
    let mut at = 0;
    if size(delta, &mut at)? != base.len() {
        return Err(DAMAGED.into());
    }
    let length = size(delta, &mut at)?;
    if length as u64 > MAX_UNPACKED {
        return Err("The repository is too large".into());
    }
    let mut found = Vec::new();
    while at < delta.len() {
        let op = byte(delta, &mut at)?;
        if op & 0x80 != 0 {
            let (mut from, mut count) = (0_usize, 0_usize);
            for bit in 0..4 {
                if op & (1 << bit) != 0 {
                    from |= usize::from(byte(delta, &mut at)?) << (8 * bit);
                }
            }
            for bit in 0..3 {
                if op & (0x10 << bit) != 0 {
                    count |= usize::from(byte(delta, &mut at)?) << (8 * bit);
                }
            }
            if count == 0 {
                count = 0x10000;
            }
            let end = from.checked_add(count).ok_or(DAMAGED)?;
            found.extend_from_slice(base.get(from..end).ok_or(DAMAGED)?);
        } else if op != 0 {
            let end = at + usize::from(op);
            found.extend_from_slice(delta.get(at..end).ok_or(DAMAGED)?);
            at = end;
        } else {
            return Err(DAMAGED.into());
        }
        if found.len() > length {
            return Err(DAMAGED.into());
        }
    }
    if found.len() != length {
        return Err(DAMAGED.into());
    }
    Ok(found)
}

fn unpack(pack: &[u8]) -> Result<Objects, String> {
    if pack.get(..4) != Some(b"PACK") {
        return Err(DAMAGED.into());
    }
    let count = pack
        .get(8..12)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u32::from_be_bytes)
        .ok_or(DAMAGED)?;
    let mut objects = Objects::default();
    // Where each object began, for deltas that name their base by distance.
    let mut offsets: HashMap<usize, Id> = HashMap::new();
    let (mut at, mut total) = (12, 0_u64);
    for _ in 0..count {
        let start = at;
        let mut next = byte(pack, &mut at)?;
        let kind = (next >> 4) & 7;
        // The size is only a hint here, the compressed stream ends by itself.
        while next & 0x80 != 0 {
            next = byte(pack, &mut at)?;
        }
        let base = match kind {
            6 => {
                let mut next = byte(pack, &mut at)?;
                let mut back = usize::from(next & 0x7f);
                while next & 0x80 != 0 {
                    next = byte(pack, &mut at)?;
                    back =
                        back.checked_add(1).and_then(|b| b.checked_mul(128)).ok_or(DAMAGED)? + usize::from(next & 0x7f);
                }
                Some(*start.checked_sub(back).and_then(|o| offsets.get(&o)).ok_or(DAMAGED)?)
            }
            7 => {
                let id: Id = pack
                    .get(at..at + 20)
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or(DAMAGED)?;
                at += 20;
                Some(id)
            }
            _ => None,
        };
        let mut stream = ZlibDecoder::new(pack.get(at..).ok_or(DAMAGED)?);
        let mut data = Vec::new();
        (&mut stream)
            .take(MAX_UNPACKED - total + 1)
            .read_to_end(&mut data)
            .map_err(|_| DAMAGED)?;
        at += usize::try_from(stream.total_in()).map_err(|_| DAMAGED)?;
        let (kind, data) = match base {
            Some(base) => {
                let (kind, base) = objects.0.get(&base).ok_or(DAMAGED)?;
                (*kind, apply(base, &data)?)
            }
            None => (kind, data),
        };
        total += data.len() as u64;
        if total > MAX_UNPACKED {
            return Err("The repository is too large".into());
        }
        let id = id_of(kind, &data);
        offsets.insert(start, id);
        objects.0.insert(id, (kind, data));
    }
    Ok(objects)
}

struct Entry {
    mode: String,
    name: Vec<u8>,
    id: Id,
}

impl Entry {
    fn is_folder(&self) -> bool {
        self.mode == "40000"
    }

    /// Git orders a folder as if its name ended with a slash.
    fn order(&self) -> Vec<u8> {
        let mut key = self.name.clone();
        if self.is_folder() {
            key.push(b'/');
        }
        key
    }
}

fn entries(mut tree: &[u8]) -> Result<Vec<Entry>, String> {
    let mut found = Vec::new();
    while !tree.is_empty() {
        let space = tree.iter().position(|b| *b == b' ').ok_or(DAMAGED)?;
        let zero = tree
            .iter()
            .position(|b| *b == 0)
            .filter(|z| *z > space)
            .ok_or(DAMAGED)?;
        let id: Id = tree
            .get(zero + 1..zero + 21)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(DAMAGED)?;
        found.push(Entry {
            mode: String::from_utf8_lossy(&tree[..space]).into_owned(),
            name: tree[space + 1..zero].to_vec(),
            id,
        });
        tree = &tree[zero + 21..];
    }
    Ok(found)
}

/// The `.json` and `.md` files below `path` on `branch`. Links and submodules are left out.
pub(super) async fn files(
    remote: Remote<'_>,
    branch: &str,
    path: &str,
    limits: &Limits,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let (commit, objects) = remote.head(branch).await?;
    let mut open = vec![(String::new(), objects.tree_of(&commit)?)];
    let (mut found, mut seen) = (BTreeMap::new(), 0);
    while let Some((folder, tree)) = open.pop() {
        for entry in entries(objects.get(&tree, TREE)?)? {
            seen += 1;
            if seen > MAX_ENTRIES {
                return Err("The repository has too many files".into());
            }
            let name = format!("{folder}{}", String::from_utf8_lossy(&entry.name));
            if entry.is_folder() {
                open.push((format!("{name}/"), entry.id));
            } else if entry.mode.starts_with("100")
                && super::wanted_file(&name)
                && (path.is_empty() || name.strip_prefix(path).is_some_and(|rest| rest.starts_with('/')))
            {
                let data = objects.get(&entry.id, BLOB)?;
                if (limits.files > 0 && found.len() == limits.files) || data.len() > limits.file_size {
                    return Err("Too many files, or one that is too large".into());
                }
                found.insert(name, data.to_vec());
            }
        }
    }
    Ok(found)
}

/// Puts `blob` at `path` below `tree`, or takes the file away when there is none, adding every new
/// object to `made`. Returns the new tree.
fn graft(
    objects: &Objects,
    tree: Option<Id>,
    path: &[&str],
    blob: Option<Id>,
    made: &mut Vec<(u8, Vec<u8>)>,
) -> Result<Id, String> {
    let mut list = match tree {
        Some(tree) => entries(objects.get(&tree, TREE)?)?,
        None => Vec::new(),
    };
    let (name, rest) = path.split_first().ok_or("That is not a file name")?;
    let at = list.iter().position(|entry| entry.name == name.as_bytes());
    let old = at.map(|at| list.remove(at));
    let entry = if rest.is_empty() {
        if old.as_ref().is_some_and(Entry::is_folder) {
            return Err("A folder is in the way of that file".into());
        }
        if blob.is_none() && old.is_none() {
            return Err("The repository has no such file".into());
        }
        blob.map(|id| ("100644", id))
    } else {
        if old.as_ref().is_some_and(|entry| !entry.is_folder()) {
            return Err("A file is in the way of that folder".into());
        }
        let id = graft(objects, old.map(|entry| entry.id), rest, blob, made)?;
        // Git keeps no empty folder.
        (id != id_of(TREE, &[])).then_some(("40000", id))
    };
    if let Some((mode, id)) = entry {
        list.push(Entry {
            mode: mode.to_owned(),
            name: name.as_bytes().to_vec(),
            id,
        });
    }
    list.sort_by_key(Entry::order);
    let mut data = Vec::new();
    for entry in list {
        data.extend_from_slice(entry.mode.as_bytes());
        data.push(b' ');
        data.extend(entry.name);
        data.push(0);
        data.extend_from_slice(&entry.id);
    }
    let id = id_of(TREE, &data);
    made.push((TREE, data));
    Ok(id)
}

fn pack(objects: &[(u8, Vec<u8>)]) -> std::io::Result<Vec<u8>> {
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend(u32::try_from(objects.len()).unwrap_or(u32::MAX).to_be_bytes());
    for (kind, data) in objects {
        let mut rest = data.len() >> 4;
        let mut next = (kind << 4) | (data.len() & 0x0f) as u8;
        while rest > 0 {
            pack.push(next | 0x80);
            next = (rest & 0x7f) as u8;
            rest >>= 7;
        }
        pack.push(next);
        let mut stream = ZlibEncoder::new(Vec::new(), Compression::default());
        stream.write_all(data)?;
        pack.extend(stream.finish()?);
    }
    let sum = Sha1::digest(&pack);
    pack.extend_from_slice(&sum);
    Ok(pack)
}

pub(super) struct Commit<'a> {
    pub path: &'a str,
    /// `None` deletes the file.
    pub content: Option<&'a str>,
    pub message: &'a str,
    /// Name and address of who wrote it, Zenith when `None`.
    pub author: Option<(&'a str, &'a str)>,
    /// Signs the commit, as the name and address the key belongs to.
    pub signer: Option<(&'a super::sign::Key, &'a str, &'a str)>,
    pub base: &'a str,
    /// Another branch for the commit, made from `base` when it is not there, `None` for `base`.
    pub branch: Option<&'a str>,
}

pub(super) async fn push(remote: Remote<'_>, change: Commit<'_>) -> Result<(), String> {
    let (refs, _) = remote.refs("git-receive-pack").await?;
    let target = format!("refs/heads/{}", change.branch.unwrap_or(change.base));
    // A branch that is there is added to, never written over: its commits would be lost.
    let from = match change.branch {
        Some(branch) if refs.contains_key(&target) => branch,
        _ => change.base,
    };
    let (parent, objects) = remote.head(from).await?;
    let mut made = Vec::new();
    let blob = change.content.map(|content| {
        made.push((BLOB, content.as_bytes().to_vec()));
        id_of(BLOB, content.as_bytes())
    });
    let path: Vec<&str> = change.path.split('/').collect();
    let old = objects.tree_of(&parent)?;
    let tree = graft(&objects, Some(old), &path, blob, &mut made)?;
    if tree == old {
        return Ok(());
    }
    let (name, email) = change.author.unwrap_or(("Zenith", "zenith@localhost"));
    let now = chrono::Utc::now().timestamp();
    // A signed commit is its signer's, or the host would not call it verified.
    let (name, email) = change.signer.map_or((name, email), |(_, name, email)| (name, email));
    let who = format!("{name} <{email}> {now} +0000");
    let header = format!(
        "tree {}\nparent {}\nauthor {who}\ncommitter {who}\n",
        hex::encode(tree),
        hex::encode(parent),
    );
    let body = format!("\n{}\n", change.message);
    let signature = change.signer.map_or_else(String::new, |(key, _, _)| {
        let signature = key.sign(format!("{header}{body}").as_bytes());
        format!("gpgsig {}\n", signature.replace('\n', "\n "))
    });
    let commit = format!("{header}{signature}{body}").into_bytes();
    let id = id_of(COMMIT, &commit);
    made.push((COMMIT, commit));

    let before = if refs.contains_key(&target) { parent } else { [0; 20] };
    let command = format!("{} {} {target}\0 report-status\n", hex::encode(before), hex::encode(id));
    let mut body = packet(command.as_bytes());
    body.extend_from_slice(b"0000");
    body.extend(pack(&made).map_err(|_| "The change could not be packed")?);
    let answer = remote.ask("git-receive-pack", Some(("git-receive-pack", body))).await?;
    let report = packets(&answer)?;
    let has = |line: String| report.iter().any(|found| found.trim_ascii_end() == line.as_bytes());
    if !has("unpack ok".to_owned()) || !has(format!("ok {target}")) {
        return Err("The repository host did not take the commit".into());
    }
    Ok(())
}
