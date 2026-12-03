//! Cards for the public objects of Pubky apps other than pubky.app (`docs/pubky-apps.md`).
//!
//! An app is one module, `pubky_apps/<app>.rs`, whose `PROFILE` names the app's namespaces under
//! `/pub/`, the kinds of object it publishes (a path pattern, how to read one, the clients that
//! open it) and the facts its cards publish; it is listed once in [`REGISTRY`], and its recorded
//! objects are in `tests/fixtures/pubky_apps/<app>/`. In a known app's namespaces only those kinds
//! are fetched: every other path (user state, private-by-intent data, files, tags) never is. An
//! app no profile knows gets the general card ([`general`]).
use crate::model::{OpenIn, ResourceMeta, Status};
use serde_json::Value;
use url::Url;

pub mod loopky;
pub mod marketplace;
pub mod posts;
pub mod rooms;

/// Every app profile, one line each, in alphabetical order of module.
#[rustfmt::skip]
pub static REGISTRY: &[&Profile] = &[
    &loopky::PROFILE,
    &marketplace::PROFILE,
    &posts::MAPS,
    &posts::MUSIC,
    &rooms::PROFILE,
];

/// One Pubky app: where its objects live and how each kind becomes a card.
pub struct Profile {
    /// Its namespaces below `/pub/`, as path segments joined by `/`: `loopky`,
    /// `app.marketplace`.
    pub namespaces: &'static [&'static str],
    /// The objects that get a card. Every other path in its namespaces is never fetched.
    pub kinds: &'static [Kind],
    /// The attribute keys its cards publish as `details.facts`.
    pub facts: &'static [&'static str],
    /// Why its objects open in no client yet, while a client link is held back: logged at
    /// startup ([`log_links_off`]) so that switching it on is not forgotten.
    pub links_off: Option<&'static str>,
}
/// Logs each app whose client links are held back, and why: once, at startup.
pub fn log_links_off() {
    for profile in REGISTRY {
        if let Some(why) = profile.links_off {
            tracing::info!(app = profile.namespaces[0], "open_in links are off: {why}");
        }
    }
}
/// One kind of object an app publishes.
pub struct Kind {
    /// The path below a namespace: literal segments, and `{name}` for any one segment.
    pub path: &'static str,
    /// Fills the card from the object's JSON. [`Read::NoCard`] when its content keeps it from
    /// having one (unlisted, withdrawn, expired, not the app's format).
    pub read: fn(&Object, &Value, &mut ResourceMeta) -> Read,
    /// The clients that open it: `url` is a template filled with `{owner}` and the path's names.
    pub open_in: &'static [Client],
    /// Whether the path is a folder of versions (a post, `{id}/{editId}.json`) read in its
    /// latest one, rather than the object itself.
    pub versions: bool,
}
pub struct Client {
    pub client: &'static str,
    pub url: &'static str,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    Card,
    NoCard,
}
/// One object of a known kind: its owner, URI and the values of its path's `{name}` segments.
pub struct Object<'a> {
    pub uri: &'a str,
    pub owner: &'a str,
    /// When the object is read: what its expiry, end or next occurrence is measured against.
    pub now: chrono::DateTime<chrono::Utc>,
    vars: Vec<(&'static str, String)>,
}
impl Object<'_> {
    /// The value of the path's `{name}` segment.
    pub fn var(&self, name: &str) -> &str {
        self.vars
            .iter()
            .find(|(n, _)| *n == name)
            .map_or("", |(_, v)| v.as_str())
    }
    /// A link the object names (`link`), relative to the object's own folder.
    pub fn link(&self, value: &str) -> Option<String> {
        link(self.uri, value)
    }
}
/// A link an object at `uri` names: `https:`, or `pubky:` in someone's public storage, with no
/// user name, password or port (as `kit::web_url` reads a service's links); absolute, or relative
/// to the object's own folder. Anything else is no link.
fn link(uri: &str, value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    Url::parse(uri)
        .ok()?
        .join(value)
        .ok()
        .filter(|u| {
            (u.scheme() == "https" || u.scheme() == "pubky" && u.path().starts_with("/pub/"))
                && u.port().is_none()
                && u.username().is_empty()
                && u.password().is_none()
        })
        .map(String::from)
}

/// Where a `pubky://` object's path leads.
pub enum Route {
    /// A kind a profile reads, with its path's values.
    Kind(&'static Profile, &'static Kind, Vec<(&'static str, String)>),
    /// Any other path in a known app's namespaces, and any path in a namespace Pinakes never
    /// fetches (`NEVER_FETCHED`): never fetched, no card (`no_card`).
    Excluded,
    /// An app no profile knows: the general card.
    General,
}
/// The namespaces whose objects Pinakes never fetches: those Nexus describes (pubky.app's own, and
/// the social specs', `/pub/social/…` in any version, their posts, events and rsvps included:
/// social events are Nexus's).
const NEVER_FETCHED: &[&str] = &["pubky.app", "social"];
/// Whether Pinakes never fetches the objects of this namespace (decoded): ingest drops their post
/// lines, so they create no resource, and one stored before the rule keeps no card (`no_card`).
pub fn never_fetched(namespace: &str) -> bool {
    NEVER_FETCHED.contains(&namespace)
}
/// The route of a `pubky://` object of another app, from its decoded path segments below
/// `/pub/` (`resolver::pubky_app`'s reading). `Excluded` for every path in a namespace Pinakes
/// never fetches (`NEVER_FETCHED`); `None` for any path inside a post of a namespace no profile
/// reads, whose post itself is `posts::ANY`'s.
pub fn route(segments: &[String]) -> Option<Route> {
    for profile in REGISTRY {
        for namespace in profile.namespaces {
            let prefix: Vec<&str> = namespace.split('/').collect();
            if segments.len() < prefix.len() || !segments.iter().zip(&prefix).all(|(s, p)| s == p) {
                continue;
            }
            let rest = &segments[prefix.len()..];
            for kind in profile.kinds {
                if let Some(vars) = matches(kind.path, rest) {
                    return Some(Route::Kind(profile, kind, vars));
                }
            }
            return Some(Route::Excluded);
        }
    }
    if segments.first().is_some_and(|app| never_fetched(app)) {
        return Some(Route::Excluded);
    }
    // A post in a namespace no profile reads (`/pub/<ns>/v1/posts/{id}`) has the general card,
    // with its namespace and kind; a path inside one (a version
    // file) is the resolver's to fetch, never an object of its own.
    if matches!(segments, [_, version, posts, ..] if version == "v1" && posts == "posts") {
        let any = &posts::ANY.kinds[0];
        return matches(any.path, segments).map(|vars| Route::Kind(&posts::ANY, any, vars));
    }
    match segments.first() {
        Some(app) if !app.is_empty() => Some(Route::General),
        _ => None,
    }
}
fn matches(pattern: &'static str, rest: &[String]) -> Option<Vec<(&'static str, String)>> {
    let parts: Vec<&'static str> = pattern.split('/').collect();
    if parts.len() != rest.len() {
        return None;
    }
    let mut vars = vec![];
    for (part, segment) in parts.into_iter().zip(rest) {
        match part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
            Some(name) if !segment.is_empty() => vars.push((name, segment.clone())),
            Some(_) => return None,
            None if part == segment => {}
            None => return None,
        }
    }
    Some(vars)
}
/// The decoded path segments of a `pubky://` object below `/pub/`.
fn segments(uri: &str) -> Option<(String, Vec<String>)> {
    let url = Url::parse(uri).ok()?;
    let owner = url.host_str()?.to_owned();
    let mut all = crate::resolver::path_segments(&url)?;
    (all.first().map(String::as_str) == Some("pub")).then(|| (owner, all.split_off(1)))
}

/// The card of an object fetched at `now`: its kind's, or the general card.
pub fn card_at(
    uri: &str,
    content_type: &str,
    body: &[u8],
    ttl: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> ResourceMeta {
    let mut doc = ResourceMeta::new(uri, "pubky", ttl);
    doc.set_type("CreativeWork");
    doc.attributes
        .insert("content_type".into(), content_type.into());
    doc.attributes
        .insert("content_length".into(), body.len().to_string());
    if let Some(app) = crate::lookups::site(uri, None, None) {
        doc.site = app;
    }
    let json = serde_json::from_slice::<Value>(body).ok();
    let Some((owner, segments)) = segments(uri) else {
        return doc;
    };
    match route(&segments) {
        Some(Route::Kind(_, kind, vars)) => {
            let object = Object {
                uri,
                owner: &owner,
                now,
                vars,
            };
            let read = match json.as_ref().filter(|v| v.is_object()) {
                Some(value) => (kind.read)(&object, value, &mut doc),
                None => Read::NoCard,
            };
            if read == Read::NoCard {
                // Kept as an object without a card, checked again as missing ones are.
                let mut empty = ResourceMeta::new(uri, "pubky", ttl);
                empty.set_type("CreativeWork");
                empty.site = doc.site;
                empty.status = Status::Missing;
                empty.withheld = true;
                return empty;
            }
            let mut links = fill(&object, kind.open_in);
            links.append(&mut doc.open_in);
            doc.open_in = links;
        }
        _ => match &json {
            Some(value) if value.is_object() => general(uri, value, &mut doc),
            _ if content_type == "text/plain" => text_file(&segments, body, &mut doc),
            Some(value) => general(uri, value, &mut doc),
            None => {}
        },
    }
    doc
}
/// How much of a plain-text file is read for its first line ([`text_file`]).
const TEXT_HEAD_BYTES: usize = 4096;
/// The card of a plain-text file (`text/plain`) of an app no profile knows, a body that is no
/// JSON object: a
/// `TextDigitalDocument` named by its file name, described by its first line that holds text,
/// its spaces collapsed, cut at 200 characters. That line is its owner's own words, so a card
/// with it is social content (`cards::social`): it refreshes within the hour and is purged with
/// its history once the file is gone. A name over 200 characters, or a name or line that holds a
/// control character, is left out (a body that is no UTF-8 text has no description); the card
/// stays.
fn text_file(segments: &[String], body: &[u8], doc: &mut ResourceMeta) {
    doc.set_type("TextDigitalDocument");
    let plain = |s: &str| !s.is_empty() && !s.chars().any(char::is_control);
    doc.name = segments
        .last()
        .map(|s| s.trim())
        .filter(|s| plain(s) && s.chars().count() <= 200)
        .map(str::to_owned);
    let head = &body[..body.len().min(TEXT_HEAD_BYTES)];
    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        // A character cut at the end of the head, not a body that is no text.
        Err(e) if e.error_len().is_none() => {
            std::str::from_utf8(&head[..e.valid_up_to()]).expect("valid up to there")
        }
        Err(_) => return,
    };
    doc.description = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| !line.is_empty())
        .filter(|line| plain(line))
        .map(|line| line.chars().take(200).collect());
}
/// The general card of an app no profile knows: the common names for a title, a text and an
/// image; a text-only object is a post. A field no stored text may hold (a NUL) or longer than
/// its cap is left out, not the card.
pub fn general(uri: &str, v: &Value, doc: &mut ResourceMeta) {
    let text = |keys: &[&str], max: usize| {
        keys.iter()
            .find_map(|k| v.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= max && !s.contains('\0'))
            .map(str::to_owned)
    };
    doc.name = text(&["name", "title", "summary", "topic", "caption"], 200);
    doc.description = text(&["description", "bio"], 2000);
    doc.image = text(
        &["image", "image_uri", "imageUrl", "cover", "avatarUrl"],
        2048,
    )
    .and_then(|s| link(uri, &s))
    .filter(|l| l.len() <= 2048);
    // An object without a title or description (a post, a note) is described by its content:
    // social content (`cards::social`), so a short excerpt that refreshes within the hour and is
    // purged with its history once the object is gone.
    if doc.name.is_none() && doc.description.is_none() {
        doc.description =
            text(&["content", "text"], usize::MAX).map(|s| s.chars().take(200).collect());
        if doc.description.is_some() {
            doc.set_type("SocialMediaPosting");
        }
    }
}
/// The client links of a kind, filled from the object's owner and path.
fn fill(object: &Object, clients: &[Client]) -> Vec<OpenIn> {
    clients
        .iter()
        .filter_map(|c| {
            let mut url = c.url.to_owned();
            while let Some(start) = url.find('{') {
                let end = start + url[start..].find('}')?;
                let name = &url[start + 1..end];
                let value = if name == "owner" {
                    object.owner
                } else {
                    object.var(name)
                };
                if value.is_empty() {
                    return None;
                }
                url.replace_range(start..=end, &crate::forms::encode(value));
            }
            Some(OpenIn {
                client: c.client.into(),
                url,
            })
        })
        .collect()
}
/// The object a client's web link names: the reverse of a kind's `open_in` template ([`fill`]),
/// for every profile that declares one. `https://loopky.app/deck/?author={owner}&id={deck}` read
/// backwards makes `https://loopky.app/deck/?id=x&author=<key>` the link of
/// `pubky://<key>/pub/loopky/decks/x/manifest.json`. The link matches a template when it is
/// `http:` or `https:` without a user name, password or port, on the template's host (or `www.`
/// before it, any letter case), its path is the template's segment by segment (a trailing slash
/// either way), and its query holds exactly the template's parameters, in any order, each once
/// (the caller drops tracking parameters first). `{owner}` must be the canonical z32 spelling of
/// a key; every other value one path segment of the object (no separator, no dot segment, no
/// control character), and the object must be one the profile reads as that kind with those
/// values ([`route`]), in the spelling the object's identity takes ([`crate::model::identity`]).
/// Anything else is no object: the link stays a web link of its own. A profile whose client links
/// are off (`links_off`) has none to read. Each client address is thus a spelling rule: a new
/// or changed `open_in` address comes with vectors in `data/spellings.json`
/// (`a_client_link_names_its_object` checks every one reads back).
pub(crate) fn web_object(uri: &str) -> Option<String> {
    let url = Url::parse(uri).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    REGISTRY
        .iter()
        .filter(|profile| profile.links_off.is_none())
        .flat_map(|profile| profile.kinds.iter().map(move |kind| (profile, kind)))
        .flat_map(|(profile, kind)| kind.open_in.iter().map(move |c| (profile, kind, c)))
        .find_map(|(profile, kind, client)| {
            let vars = template_vars(client.url, host, &url)?;
            object_of(profile, kind, &vars)
        })
}
/// The values a link holds for a client template's `{name}` parts, when it matches the template
/// ([`web_object`]).
fn template_vars(template: &str, host: &str, url: &Url) -> Option<Vec<(String, String)>> {
    let rest = template.strip_prefix("https://")?;
    let (authority, rest) = rest.split_once('/')?;
    if host != authority && host.strip_prefix("www.") != Some(authority) {
        return None;
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut vars: Vec<(String, String)> = vec![];
    let mut take = |part: &str, value: String| -> Option<()> {
        match part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
            Some(name) if !value.is_empty() && !vars.iter().any(|(n, _)| n == name) => {
                vars.push((name.to_owned(), value));
                Some(())
            }
            None if part == value => Some(()),
            _ => None,
        }
    };
    let wanted: Vec<&str> = if path.is_empty() {
        vec![]
    } else {
        path.strip_suffix('/').unwrap_or(path).split('/').collect()
    };
    let link_path = url.path();
    let got: Vec<String> = link_path
        .strip_suffix('/')
        .unwrap_or(link_path)
        .split('/')
        .skip(1)
        .map(|s| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8()
                .ok()
                .map(|s| s.into_owned())
        })
        .collect::<Option<_>>()?;
    if wanted.len() != got.len() {
        return None;
    }
    for (part, value) in wanted.into_iter().zip(got) {
        take(part, value)?;
    }
    let wanted: Vec<(&str, &str)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .collect();
    let got: Vec<(String, String)> = url
        .query_pairs()
        .map(|(n, v)| (n.into_owned(), v.into_owned()))
        .collect();
    if wanted.len() != got.len() {
        return None;
    }
    // As many parameters as the template's, each of its names found: none twice, none other.
    for (name, part) in wanted {
        let (_, value) = got.iter().find(|(n, _)| n == name)?;
        take(part, value.clone())?;
    }
    Some(vars)
}
/// The `pubky://` object of `kind` with these template values, when the profile reads it as
/// that kind with the same values.
fn object_of(profile: &Profile, kind: &Kind, vars: &[(String, String)]) -> Option<String> {
    let value = |name: &str| {
        vars.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    let owner = value("owner")?;
    owner
        .parse::<pkarr::PublicKey>()
        .ok()
        .filter(|key| crate::nexus::valid_author(owner) && key.to_z32() == owner)?;
    let segment = |v: &str| {
        !v.is_empty()
            && v != "."
            && v != ".."
            && !v.chars().any(|c| c == '/' || c == '\\' || c.is_control())
    };
    // The object's path as the URL parser spells it (as identity does): a value's own
    // characters stay, a separator or `%` is escaped.
    let mut object = Url::parse(&format!(
        "pubky://{owner}/pub/{}",
        profile.namespaces.first()?
    ))
    .ok()?;
    {
        let mut path = object.path_segments_mut().ok()?;
        for part in kind.path.split('/') {
            match part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
                Some(name) => path.push(value(name).filter(|v| segment(v))?),
                None => path.push(part),
            };
        }
    }
    // Every template value names a part of the object's path (else the link says more than the
    // object, and is no spelling of it).
    if vars
        .iter()
        .any(|(n, _)| n != "owner" && !kind.path.contains(&format!("{{{n}}}")))
    {
        return None;
    }
    // The object in its identity's spelling; a link whose object has none (too long) is no
    // object, and folds by the rules after this one.
    let (_, object, _) = crate::model::identity(object.as_str()).ok()?;
    let (read_owner, read) = segments(&object)?;
    match route(&read)? {
        Route::Kind(p, k, read_vars)
            if std::ptr::eq(p, profile)
                && std::ptr::eq(k, kind)
                && read_owner == owner
                && read_vars.iter().all(|(n, v)| value(n) == Some(v.as_str())) =>
        {
            Some(object)
        }
        _ => None,
    }
}
/// The client links of an object by its URI alone: what a card shows before its object is read.
pub fn open_in(uri: &str) -> Vec<OpenIn> {
    let Some((owner, segments)) = segments(uri) else {
        return vec![];
    };
    match route(&segments) {
        Some(Route::Kind(_, kind, vars)) => fill(
            &Object {
                uri,
                owner: &owner,
                now: chrono::Utc::now(),
                vars,
            },
            kind.open_in,
        ),
        _ => vec![],
    }
}
/// Whether a `pubky://` object is in a known app's namespace, of a kind its profile reads or not,
/// or in a namespace Pinakes never fetches.
pub fn known(uri: &str) -> bool {
    segments(uri).is_some_and(|(_, s)| matches!(route(&s), Some(Route::Kind(..) | Route::Excluded)))
}
/// Whether a `pubky://` object is a folder of versions (`Kind::versions`).
pub fn versioned(uri: &str) -> bool {
    segments(uri)
        .is_some_and(|(_, s)| matches!(route(&s), Some(Route::Kind(_, kind, _)) if kind.versions))
}
/// Whether a `pubky://` object is never fetched: in a known app's namespace but of no kind its
/// profile reads, or in a namespace Pinakes never fetches.
pub fn excluded(uri: &str) -> bool {
    segments(uri).is_some_and(|(_, s)| matches!(route(&s), Some(Route::Excluded)))
}
/// The card of an object that is never fetched (`excluded`): a missing `CreativeWork` with
/// nothing of the object, confirmed at once (`withheld`).
pub fn no_card(uri: &str, ttl_secs: u64) -> ResourceMeta {
    let mut doc = ResourceMeta::new(uri, "pubky", ttl_secs);
    doc.set_type("CreativeWork");
    doc.status = Status::Missing;
    doc.withheld = true;
    doc
}
/// The profile whose namespace holds a `pubky://` object.
pub fn profile(uri: &str) -> Option<&'static Profile> {
    let (_, segments) = segments(uri)?;
    match route(&segments)? {
        Route::Kind(profile, _, _) => Some(profile),
        _ => None,
    }
}
/// Every attribute a `pubky` card may store: the content type and length, and every profile's
/// facts.
pub fn attributes() -> &'static [&'static str] {
    static ALL: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        let mut all: Vec<&str> = crate::resolver::pubky::ATTRIBUTES.to_vec();
        for key in REGISTRY.iter().flat_map(|p| p.facts.iter().copied()) {
            if !all.contains(&key) {
                all.push(key);
            }
        }
        all
    })
}
/// `details.facts` of a `pubky` card: its profile's facts.
pub fn facts(doc: &ResourceMeta) -> Option<std::collections::BTreeMap<String, String>> {
    if doc.source != "pubky" {
        return None;
    }
    let profile = profile(&doc.url)?;
    let facts: std::collections::BTreeMap<String, String> = doc
        .attributes
        .iter()
        .filter(|(k, v)| profile.facts.contains(&k.as_str()) && !v.trim().is_empty())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    (!facts.is_empty()).then_some(facts)
}

/// Helpers for the profiles' readers.
pub mod read {
    use serde_json::Value;

    /// The first of `keys` that holds a non-empty string, trimmed, without the NUL characters
    /// no stored text may hold.
    pub fn text(v: &Value, keys: &[&str]) -> Option<String> {
        keys.iter()
            .find_map(|k| v.get(*k).and_then(Value::as_str))
            .map(|s| s.replace('\0', ""))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }
    /// A number as a fact: an integer without a fraction, else as written.
    pub fn number(v: &Value) -> Option<String> {
        let n = v.as_f64().filter(|n| n.is_finite())?;
        Some(if n.fract() == 0.0 && n.abs() < 1e15 {
            format!("{}", n as i64)
        } else {
            n.to_string()
        })
    }
    /// An amount of money from its minor units and exponent: `{100, "USD", 2}` is `1.00 USD`.
    pub fn money(v: &Value) -> Option<String> {
        let amount = v.get("amountMinor")?.as_i64()?;
        let currency = v.get("currency")?.as_str()?;
        let exponent = v.get("exponent")?.as_u64().filter(|e| *e <= 18)? as u32;
        if currency.is_empty()
            || currency.len() > 12
            || !currency.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return None;
        }
        let sign = if amount < 0 { "-" } else { "" };
        let digits = amount.unsigned_abs().to_string();
        let width = exponent as usize + 1;
        let digits = format!("{digits:0>width$}");
        let (whole, fraction) = digits.split_at(digits.len() - exponent as usize);
        Some(if fraction.is_empty() {
            format!("{sign}{whole} {currency}")
        } else {
            format!("{sign}{whole}.{fraction} {currency}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every client address of every profile reads back: an object's `open_in` link is a
    /// spelling of the object ([`web_object`]), and each address has a vector in
    /// `data/spellings.json` (a new or changed address is a spelling rule change).
    #[test]
    fn a_client_link_names_its_object() {
        let owner = "3jubjyq4fkh4dq38exrpuo8we6xta8a6rhxnjjzyoo7j4r3f4rjo";
        let vectors: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../../../../data/spellings.json"))
                .map(|v: serde_json::Value| v["vectors"].as_array().cloned().unwrap_or_default())
                .unwrap();
        let mut checked = 0;
        for profile in REGISTRY.iter().filter(|p| p.links_off.is_none()) {
            for kind in profile.kinds.iter().filter(|k| !k.open_in.is_empty()) {
                let path: Vec<String> = kind
                    .path
                    .split('/')
                    .map(
                        |part| match part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
                            Some(_) => "sample-0001".to_owned(),
                            None => part.to_owned(),
                        },
                    )
                    .collect();
                let object = format!(
                    "pubky://{owner}/pub/{}/{}",
                    profile.namespaces[0],
                    path.join("/")
                );
                let links = open_in(&object);
                assert_eq!(links.len(), kind.open_in.len(), "{object}");
                for (link, client) in links.iter().zip(kind.open_in) {
                    assert_eq!(
                        web_object(&link.url).as_deref(),
                        Some(object.as_str()),
                        "{}",
                        link.url
                    );
                    let stem = client.url.split('{').next().unwrap();
                    assert!(
                        vectors.iter().any(|v| v["rule"] == "app_link"
                            && v["link"].as_str().is_some_and(|l| l.starts_with(stem))),
                        "no app_link vector for {}",
                        client.url
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked >= 4, "{checked}");
    }
}
