//! Commits signed with an SSH key, in the form `git verify-commit` reads.
//! Dependencies: ring, sha2, base64.
//! Main functions: Key::read, Key::sign. Side effects: none.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use sha2::{Digest as _, Sha512};

const UNREADABLE: &str = "The signing key is an ed25519 SSH private key without a passphrase";

pub(super) struct Key(Ed25519KeyPair);

/// One length-prefixed field of the SSH wire format.
fn take<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = data.split_first_chunk::<4>()?;
    let (field, rest) = rest.split_at_checked(u32::from_be_bytes(*length) as usize)?;
    *data = rest;
    Some(field)
}

fn put(into: &mut Vec<u8>, field: &[u8]) {
    into.extend_from_slice(&u32::try_from(field.len()).unwrap_or(u32::MAX).to_be_bytes());
    into.extend_from_slice(field);
}

/// The seed of an `openssh-key-v1` file.
fn seed(text: &str) -> Option<[u8; 32]> {
    let body: String = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let data = STANDARD.decode(body).ok()?;
    let mut data = data.strip_prefix(b"openssh-key-v1\0")?;
    if take(&mut data)? != b"none" {
        return None;
    }
    take(&mut data)?;
    take(&mut data)?;
    data = data.get(4..)?;
    take(&mut data)?;
    // Two equal check numbers come before the key itself.
    let mut private = take(&mut data)?.get(8..)?;
    if take(&mut private)? != b"ssh-ed25519" {
        return None;
    }
    take(&mut private)?;
    take(&mut private)?.get(..32)?.try_into().ok()
}

impl Key {
    pub(super) fn read(text: &str) -> Result<Self, String> {
        seed(text)
            .and_then(|seed| Ed25519KeyPair::from_seed_unchecked(&seed).ok())
            .map(Self)
            .ok_or_else(|| UNREADABLE.into())
    }

    /// The armoured `SSHSIG` of a commit, in the namespace git signs in.
    pub(super) fn sign(&self, commit: &[u8]) -> String {
        let mut signed = b"SSHSIG".to_vec();
        for field in [&b"git"[..], b"", b"sha512", &Sha512::digest(commit)] {
            put(&mut signed, field);
        }
        let mut public = Vec::new();
        put(&mut public, b"ssh-ed25519");
        put(&mut public, self.0.public_key().as_ref());
        let mut signature = Vec::new();
        put(&mut signature, b"ssh-ed25519");
        put(&mut signature, self.0.sign(&signed).as_ref());
        let mut whole = b"SSHSIG\0\0\0\x01".to_vec();
        for field in [&public[..], b"git", b"", b"sha512", &signature] {
            put(&mut whole, field);
        }
        let body = STANDARD.encode(whole);
        let lines: Vec<&str> = body
            .as_bytes()
            .chunks(70)
            .filter_map(|line| std::str::from_utf8(line).ok())
            .collect();
        format!(
            "-----BEGIN SSH SIGNATURE-----\n{}\n-----END SSH SIGNATURE-----",
            lines.join("\n")
        )
    }
}
