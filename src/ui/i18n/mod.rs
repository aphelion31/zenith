//! The interface in other languages. Pages are written in English and translated as a whole just
//! before they leave, from a catalogue of the language built into the binary.
//! Dependencies: html, platform (users.default_language). Main functions: translate, resolve.
//! Side effects: resolve reads the preferences of the teams and the org.

mod html;
#[cfg(test)]
mod tests;

use std::{cell::RefCell, collections::HashMap, sync::LazyLock};

use axum::{
    body::{Body, to_bytes},
    extract::Request,
    http::header,
    middleware::Next,
    response::Response,
};
use sqlx::PgPool;

/// One language the interface speaks.
pub struct Language {
    /// IETF tag, as the preferences store it.
    pub tag: &'static str,
    /// Its name in itself.
    pub name: &'static str,
    /// Nothing for English, which the pages are written in.
    words: Option<&'static LazyLock<Catalogue>>,
}

static SPANISH: LazyLock<Catalogue> = LazyLock::new(|| Catalogue::read(include_str!("es-ES.tsv")));
static FRENCH: LazyLock<Catalogue> = LazyLock::new(|| Catalogue::read(include_str!("fr-FR.tsv")));
static PORTUGUESE_BR: LazyLock<Catalogue> = LazyLock::new(|| Catalogue::read(include_str!("pt-BR.tsv")));
static JAPANESE: LazyLock<Catalogue> = LazyLock::new(|| Catalogue::read(include_str!("ja-JP.tsv")));
static CHINESE_HANS: LazyLock<Catalogue> = LazyLock::new(|| Catalogue::read(include_str!("zh-Hans.tsv")));
static GERMAN: LazyLock<Catalogue> = LazyLock::new(|| Catalogue::read(include_str!("de-DE.tsv")));
static INDONESIAN: LazyLock<Catalogue> = LazyLock::new(|| Catalogue::read(include_str!("id-ID.tsv")));

/// What the preference forms offer. Only languages with a full catalogue belong here.
pub const LANGUAGES: [Language; 8] = [
    Language {
        tag: "en-US",
        name: "English",
        words: None,
    },
    Language {
        tag: "de-DE",
        name: "Deutsch",
        words: Some(&GERMAN),
    },
    Language {
        tag: "id-ID",
        name: "Bahasa Indonesia",
        words: Some(&INDONESIAN),
    },
    Language {
        tag: "es-ES",
        name: "Español",
        words: Some(&SPANISH),
    },
    Language {
        tag: "fr-FR",
        name: "Français",
        words: Some(&FRENCH),
    },
    Language {
        tag: "pt-BR",
        name: "Português (Brasil)",
        words: Some(&PORTUGUESE_BR),
    },
    Language {
        tag: "ja-JP",
        name: "日本語",
        words: Some(&JAPANESE),
    },
    Language {
        tag: "zh-Hans",
        name: "简体中文",
        words: Some(&CHINESE_HANS),
    },
];

/// The choices of a preference form; `none` names what an empty choice stands for.
pub fn choices(none: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut out = vec![("", none), (DETECT, "Follow the browser")];
    out.extend(LANGUAGES.iter().map(|l| (l.tag, l.name)));
    out
}

/// The value of a preference or of the server default that asks the browser.
pub const DETECT: &str = "detect";

/// The language of a tag. A region we have no catalogue of takes that of its language.
fn language(tag: &str) -> Option<&'static Language> {
    let primary = |tag: &str| tag.split(['-', '_']).next().unwrap_or_default().to_ascii_lowercase();
    LANGUAGES.iter().find(|l| l.tag.eq_ignore_ascii_case(tag)).or_else(|| {
        let wanted = primary(tag);
        if wanted == "zh" {
            // Chinese goes by script, which the region implies when the tag does not say it.
            let traditional = tag
                .split(['-', '_'])
                .skip(1)
                .any(|part| ["hant", "tw", "hk", "mo"].contains(&part.to_ascii_lowercase().as_str()));
            let script = if traditional { "zh-Hant" } else { "zh-Hans" };
            return LANGUAGES.iter().find(|l| l.tag == script);
        }
        LANGUAGES.iter().find(|l| primary(l.tag) == wanted)
    })
}

/// The first language the browser asks for that we speak.
fn detected(header: &str) -> Option<&'static Language> {
    let mut wanted: Vec<(f32, &str)> = header
        .split(',')
        .filter_map(|part| {
            let mut pieces = part.split(';');
            let tag = pieces.next()?.trim();
            let weight = pieces.find_map(|p| p.trim().strip_prefix("q=")?.parse().ok());
            Some((weight.unwrap_or(1.0), tag))
        })
        .filter(|(weight, _)| *weight > 0.0)
        .collect();
    // Stable, so equal weights keep the order of the header.
    wanted.sort_by(|a, b| b.0.total_cmp(&a.0));
    wanted.iter().find_map(|(_, tag)| language(tag))
}

/// Who the page being made is for.
type Reader = (PgPool, i64, i64);

tokio::task_local! {
    static READER: RefCell<Option<Reader>>;
}

/// Remembers who asks, so the page can be made in their language. Account 0 is a visitor of the
/// org who has not signed in.
pub fn note(pool: &PgPool, org_id: i64, account_id: i64) {
    // Outside a page request there is nothing to translate.
    let _ = READER.try_with(|reader| *reader.borrow_mut() = Some((pool.clone(), org_id, account_id)));
}

/// The preference of the account, else of one of its teams, else of the org, else
/// `users.default_language`.
async fn preferred((pool, org_id, account_id): &Reader) -> Option<String> {
    // Teams are stored under their negated id, the org under 0.
    let chosen: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(
        "SELECT p.data ->> 'language' FROM preference p
         LEFT JOIN team_member m ON m.team_id = -p.account_id AND m.account_id = $2
         WHERE p.org_id = $1 AND p.data ->> 'language' <> ''
             AND (p.account_id IN (0, $2) OR m.account_id IS NOT NULL)
         ORDER BY p.account_id = 0, p.account_id < 0, p.account_id DESC LIMIT 1",
    )
    .bind(org_id)
    .bind(account_id)
    .fetch_optional(pool)
    .await;
    match chosen {
        Ok(Some(tag)) => Some(tag),
        Ok(None) => crate::platform::stored(pool, "users.default_language").await,
        Err(error) => {
            tracing::warn!(%error, "the language preference could not be read");
            None
        }
    }
}

/// Translates the pages and fragments a handler made into the language of who asked. English is
/// sent as it is, without being looked at.
pub async fn translate(request: Request, next: Next) -> Response {
    let accept = request
        .headers()
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let (response, reader) = READER
        .scope(RefCell::new(None), async {
            let response = next.run(request).await;
            (response, READER.with(|reader| reader.borrow_mut().take()))
        })
        .await;
    let headers = response.headers();
    let page = headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/html"));
    // A file to download is left as it is.
    let Some(reader) = reader.filter(|_| page && !headers.contains_key(header::CONTENT_DISPOSITION)) else {
        return response;
    };
    let chosen = match preferred(&reader).await.as_deref() {
        Some(DETECT) => detected(&accept),
        tag => tag.and_then(language),
    };
    let Some((language, words)) = chosen.and_then(|l| Some((l, l.words?))) else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let body = match std::str::from_utf8(&bytes) {
        Ok(html) => Body::from(html::rewrite(html, language.tag, words)),
        Err(_) => Body::from(bytes),
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, body)
}

/// A text with `{}` where a value stands.
struct Pattern {
    /// The fixed pieces around the values.
    pieces: Vec<String>,
    /// The translation, where `{}` takes the values in turn and `{2}` the second one.
    to: String,
}

#[derive(Default)]
pub struct Catalogue {
    exact: HashMap<String, String>,
    patterns: Vec<Pattern>,
    /// What the page hands to `app.js`, as a JSON object.
    script: String,
    /// Which plural form a count takes, named by the line `# plural <rule>`.
    plural: String,
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Catalogue {
    /// Lines of `English<TAB>translation`. Lines that start with `#` are notes, and what follows
    /// the line `# script` is for `app.js` too.
    fn read(file: &str) -> Self {
        let mut out = Self::default();
        let mut script = serde_json::Map::new();
        let mut for_script = false;
        for line in file.lines() {
            for_script = for_script || line == "# script";
            if let Some(rule) = line.strip_prefix("# plural ") {
                out.plural = rule.trim().to_owned();
            }
            if line.starts_with('#') {
                continue;
            }
            let Some((from, to)) = line.split_once('\t') else {
                continue;
            };
            let (from, to) = (squeeze(from), to.trim().to_owned());
            if for_script {
                script.insert(from.clone(), to.clone().into());
            }
            // `[one] key` holds another plural form of `key`.
            if from.contains("{}") && !from.starts_with('[') {
                let pieces = from.split("{}").map(str::to_owned).collect();
                out.patterns.push(Pattern { pieces, to: to.clone() });
            }
            out.exact.insert(from, to);
        }
        // The pattern with the most fixed text is the closest one.
        out.patterns
            .sort_by_key(|p| std::cmp::Reverse(p.pieces.iter().map(String::len).sum::<usize>()));
        out.script = serde_json::Value::Object(script).to_string();
        out
    }

    fn find(&self, text: &str) -> Option<String> {
        let text = squeeze(text);
        if let Some(found) = self.exact.get(&text) {
            return Some(found.clone());
        }
        self.patterns.iter().find_map(|pattern| {
            let values = pattern.matches(&text)?;
            // Only texts with one value have other forms: that value is the count.
            let form = match values.as_slice() {
                [count] => count
                    .parse()
                    .ok()
                    .and_then(|n| category(&self.plural, n))
                    .and_then(|category| self.exact.get(&format!("[{category}] {}", pattern.pieces.join("{}")))),
                _ => None,
            };
            Some(fill(form.unwrap_or(&pattern.to), &values))
        })
    }
}

/// The plural category of `n` under `rule`, after CLDR; none for the form of the plain line.
fn category(rule: &str, n: u64) -> Option<&'static str> {
    let few = (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100));
    match rule {
        "one" if n == 1 => Some("one"),
        // French and Brazilian Portuguese count nothing as one.
        "zero-one" if n <= 1 => Some("one"),
        "east-slavic" if n % 10 == 1 && n % 100 != 11 => Some("one"),
        "east-slavic" | "polish" if few => Some("few"),
        "polish" if n == 1 => Some("one"),
        "east-slavic" | "polish" => Some("many"),
        "czech" if n == 1 => Some("one"),
        "czech" if (2..=4).contains(&n) => Some("few"),
        _ => None,
    }
}

impl Pattern {
    fn matches<'a>(&self, text: &'a str) -> Option<Vec<&'a str>> {
        let (first, others) = self.pieces.split_first()?;
        let mut rest = text.strip_prefix(first.as_str())?;
        let mut values = Vec::new();
        for (i, piece) in others.iter().enumerate() {
            let at = if i + 1 == others.len() {
                rest.len()
                    .checked_sub(piece.len())
                    .filter(|_| rest.ends_with(piece.as_str()))?
            } else {
                rest.find(piece.as_str()).filter(|_| !piece.is_empty())?
            };
            // A value is never empty, so a text without it is not this pattern.
            if at == 0 {
                return None;
            }
            values.push(&rest[..at]);
            rest = &rest[at + piece.len()..];
        }
        Some(values)
    }
}

/// The translation with its values in place.
fn fill(to: &str, values: &[&str]) -> String {
    let mut out = String::new();
    let mut next = 0;
    let mut to = to;
    while let Some(open) = to.find('{') {
        out.push_str(&to[..open]);
        to = &to[open..];
        let Some(close) = to.find('}') else { break };
        let index = match &to[1..close] {
            "" => {
                next += 1;
                Some(next - 1)
            }
            number => number.parse::<usize>().ok().and_then(|n| n.checked_sub(1)),
        };
        match index.and_then(|i| values.get(i)) {
            Some(value) => out.push_str(value),
            None => out.push_str(&to[..=close]),
        }
        to = &to[close + 1..];
    }
    out.push_str(to);
    out
}
