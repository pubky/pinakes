//! Links that carry a credential: a calendar provider's secret share link, or a query parameter
//! that names a token, key or signature. Pinakes never previews one on request and never passes
//! one to another service (an archive, an oEmbed provider, a hub); a link someone posted is still
//! read from its own site. The provider patterns are those `scripts/verify-no-capability-urls`
//! keeps out of the repository; `tests/fixtures/capability_urls.json` holds the probes both check.
use std::{
    any::TypeId,
    cell::Cell,
    collections::{BTreeMap, HashMap},
};
use url::Url;

/// Query keys that carry a credential, compared after percent-decoding as [`credential_key`]
/// reads them (without case and with only ASCII letters and digits, so `k-e-y` is `key`). A key
/// that ends with one of [`CREDENTIAL_STEMS`] carries one too.
pub const CREDENTIAL_KEYS: &[&str] = &[
    "token",
    "access_token",
    "id_token",
    "refresh_token",
    "auth",
    "key",
    "api_key",
    "apikey",
    "secret",
    "sig",
    "signature",
    "password",
    "authorization",
    "jwt",
    "authorization_code",
    "oauth_code",
    "connect.sid",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "x-goog-signature",
    "x-goog-credential",
];

/// Endings of a key that carries a credential, read after [`credential_key`] lowercases the key
/// and keeps only its ASCII letters and digits: `client_secret`, `X-Api-Key`, `access.key`,
/// `api key`, `user[password]`, `private_token`,
/// `oauth_token`, `session_id`, `jsessionid`, `PHPSESSID`, `X-Authorization`, `access_jwt`. `key`,
/// `auth` and `sig` stay exact keys only: as endings they would take `monkey`, `hotkey`, `oauth`
/// and the like.
pub const CREDENTIAL_STEMS: &[&str] = &[
    "token",
    "secret",
    "secretkey",
    "privatekey",
    "apikey",
    "accesskey",
    "password",
    "passwd",
    "passphrase",
    "signature",
    "credential",
    "credentials",
    "sessionid",
    "sessid",
    "authorization",
    "jwt",
];

/// Keys that carry a credential only with an opaque value ([`credential_pair`]): a session's ID
/// (`sid=…`, `session=…`) is a random string of letters and digits, while public pages name a
/// numbered record or a word with the same keys (PubChem's `sid=3243128`, a programme's
/// `session=12` or `session=keynote`, a stream's `sid=1`).
const SESSION_KEYS: &[&str] = &["sid", "session"];

/// Keys a stem ends that carry no credential, as [`credential_key`] reads them. Each is a public
/// list's page cursor: `pageToken` and `nextPageToken` (Google's and YouTube's lists),
/// `prevPageToken`, `previousPageToken` and `continuationToken` (Azure's): an opaque place in a
/// list anyone may read, naming no person and no session. A sync token (`syncToken`) and a CSRF
/// token stay credentials: one is a user's own state, the other a session's.
const PUBLIC_KEYS: &[&str] = &[
    "pagetoken",
    "nextpagetoken",
    "prevpagetoken",
    "previouspagetoken",
    "continuationtoken",
];

/// Whether `key`, a query or fragment key as decoded, names a credential. The key is read as
/// [`fold`] reads it, lowercased with only its ASCII letters and digits (`api key`, `api+key`,
/// `Client.Secret`, `user[password]` and `access_token[]` as a PHP or Rails backend reads them):
/// it is one of [`CREDENTIAL_KEYS`] read the same way, or it ends with a [`CREDENTIAL_STEMS`] stem
/// and is not one of [`PUBLIC_KEYS`].
pub fn credential_key(key: &str) -> bool {
    let key = fold(key);
    !key.is_empty()
        && (CREDENTIAL_KEYS
            .iter()
            .any(|exact| folded(exact).eq(key.bytes()))
            || (!PUBLIC_KEYS.contains(&key.as_str())
                && CREDENTIAL_STEMS.iter().any(|stem| key.ends_with(stem))))
}

/// Whether a key and its value, as decoded, carry a credential: a [`credential_key`], or one of
/// [`SESSION_KEYS`] (read as [`fold`] reads it) whose value is opaque: at least 12 characters
/// among them an ASCII letter and an ASCII digit (`abc123def456`), or at least 16 with an upper
/// case letter right after a lower case one (a random token without a digit, `QmFzZTY0…`). A
/// word, a number, a short name with a year (`keynote2025`) or title-cased words
/// (`Plenary-Session-Day`) are a record's.
pub fn credential_pair(key: &str, value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    let has = |test: fn(&char) -> bool| chars.iter().any(test);
    let inner_capital = chars
        .windows(2)
        .any(|pair| pair[0].is_ascii_lowercase() && pair[1].is_ascii_uppercase());
    credential_key(key)
        || (SESSION_KEYS.contains(&fold(key).as_str())
            && ((chars.len() >= 12 && has(char::is_ascii_alphabetic) && has(char::is_ascii_digit))
                || (chars.len() >= 16 && inner_capital)))
}

/// [`credential_pair`] over the pairs of one query or one fragment, asked for each in turn: also
/// true from the pair on that completes an OAuth sign-in's answer, a `code` and a `state` that
/// both have a value. A `code` alone is a country's, a product's or a voucher's.
fn credential_pairs() -> impl Fn(&str, &str) -> bool {
    let (code, state) = (Cell::new(false), Cell::new(false));
    move |key, value| {
        if !value.is_empty() {
            code.set(code.get() || folded(key).eq(*b"code"));
            state.set(state.get() || folded(key).eq(*b"state"));
        }
        credential_pair(key, value) || (code.get() && state.get())
    }
}

/// A key's ASCII letters and digits, lowercased: what [`credential_key`] compares.
fn fold(key: &str) -> String {
    folded(key).map(char::from).collect()
}

/// [`fold`] without a new string, for the exact keys compared on every key read.
fn folded(key: &str) -> impl Iterator<Item = u8> + '_ {
    key.bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase())
}

/// Whether `uri` carries a credential ([`is_capability_url`]); a URI that is not a URL does not.
pub fn is_capability(uri: &str) -> bool {
    Url::parse(uri).is_ok_and(|url| is_capability_url(&url))
}

/// Whether `url` carries a credential: a password in its user info, or in a web or calendar link
/// any user info (a name alone may be a token, as in `https://TOKEN@host/`), a calendar provider's secret
/// share path, or a credential key ([`credential_key`]) or an OAuth answer (`code` with `state`)
/// in its query (its parameters separated
/// by `&` or `;`, as in `?x=1;token=…`), or with a value in its form-encoded
/// fragment or in any part of it after a `?`, `#` or `;` (an OAuth callback's `#access_token=…`,
/// a hash router's `#/reset?token=…` or `#/reset;token=…`, an OAuth answer after a route,
/// `#/cb#access_token=…`; a key may start with an old hash router's `/` or `!/`, as in
/// `#/access_token=…`; a plain anchor such as `#key` is a place in the page).
///
/// A `webcal:` or `webcals:` link, also one written without its `//`, is read as it is fetched, an
/// https URL (`webcal_web_url`): its host decoded and mapped as an https URL's (`%2E`, an
/// ideographic full stop, IDNA), so no spelling of a provider's host passes as another host.
pub fn is_capability_url(url: &Url) -> bool {
    if url.password().is_some() {
        return true;
    }
    if !matches!(url.scheme(), "http" | "https" | "webcal" | "webcals") {
        return false;
    }
    if !url.username().is_empty() {
        return true;
    }
    if let Some(fetched) = webcal_web_url(url) {
        return is_capability_url(&fetched);
    }
    // Decoded, with its full stops as dots: an opaque host (a `webcal:` link that is no URL
    // over https) is read as the provider would.
    let host = percent_encoding::percent_decode_str(url.host_str().unwrap_or_default())
        .decode_utf8_lossy()
        .replace(['\u{3002}', '\u{ff0e}', '\u{ff61}'], ".")
        .trim_end_matches('.')
        .to_lowercase();
    // `/%6Fwa/calendar/` is `/owa/calendar/` to the provider.
    let path = percent_encoding::percent_decode_str(url.path())
        .decode_utf8_lossy()
        .to_ascii_lowercase();
    secret_share(&host, &path)
        || url.query().is_some_and(|query| {
            let credential = credential_pairs();
            query.split(';').any(|form| {
                url::form_urlencoded::parse(form.as_bytes())
                    .any(|(key, value)| credential(&key, &value))
            })
        })
        || url
            .fragment()
            .is_some_and(|fragment| fragment_credential(fragment, &credential_pairs()))
}

/// The https URL a `webcal:` or `webcals:` link names, its `//` written or not
/// (`webcal:cal.example/feed.ics`); `None` for any other link, or when it names no host.
fn webcal_web_url(url: &Url) -> Option<Url> {
    if !matches!(url.scheme(), "webcal" | "webcals") {
        return None;
    }
    let rest = &url.as_str()[url.scheme().len() + 1..];
    Url::parse(&format!("https://{}", rest.trim_start_matches('/'))).ok()
}

/// The https URL a `webcal://` or `webcals://` link is fetched as, the scheme replaced and the
/// rest as written (`event::calendar::canonical_feed` reads it so); `None` for any other link.
pub fn webcal_as_https(uri: &str) -> Option<String> {
    uri.strip_prefix("webcals://")
        .or_else(|| uri.strip_prefix("webcal://"))
        .map(|rest| format!("https://{rest}"))
}

/// Whether `fragment`, as a form and in each part of it after a `?`, `#` or `;`, has a key that
/// `credential` names with a value. The fragment is read once, in the parts between those and
/// `&`: a part's key ends at its `=`, is decoded (`%2F`, `+`) and may then start with a hash
/// router's `/` or `!`; it has a value when something other than `&` follows the `=`. A key never
/// holds one of those separators, so no credential key is missed.
fn fragment_credential(fragment: &str, credential: &impl Fn(&str, &str) -> bool) -> bool {
    let bytes = fragment.as_bytes();
    let mut start = 0;
    while start <= bytes.len() {
        let end = bytes[start..]
            .iter()
            .position(|b| matches!(b, b'?' | b'#' | b';' | b'&'))
            .map_or(bytes.len(), |at| start + at);
        if let Some(equals) = bytes[start..end].iter().position(|&b| b == b'=') {
            let has_value = bytes.get(start + equals + 1).is_some_and(|&b| b != b'&');
            let decode = |part: &str| {
                percent_encoding::percent_decode_str(&part.replace('+', " "))
                    .decode_utf8_lossy()
                    .into_owned()
            };
            let key = decode(&fragment[start..start + equals]);
            let value = decode(&fragment[start + equals + 1..end]);
            if has_value && credential(key.trim_start_matches(&['/', '!'][..]), &value) {
                return true;
            }
        }
        start = end + 1;
    }
    false
}

/// Drops from `value`, a document as it is stored, every URL that carries a credential but `own`,
/// the link the resource is read by, as written. Another spelling of `own` (the same identity:
/// the case of its host, a default port) is kept only when `own` carries a credential itself and
/// the spelling adds none to it: no user info and no credential key in its fragment, the two
/// parts an identity leaves out. Another spelling of a public link may add one, and goes. The
/// backstop at each write, whichever path put a URL there. A link inside text goes alone, keeping
/// the words around it ([`scrub_text`]). A whole URL goes, or else the list entry or object
/// around it when a `T` would not read back without the URL; where a `T` cannot do without it, it
/// names `own` instead. Whether anything went.
pub fn strip<T: serde::de::DeserializeOwned + 'static>(
    value: &mut serde_json::Value,
    own: &str,
) -> bool {
    let own_id = Url::parse(own)
        .is_ok_and(|url| is_capability_url(&url))
        .then(|| crate::model::identity(own).ok().map(|(id, _, _)| id))
        .flatten();
    let adds_nothing = |s: &str| {
        Url::parse(s).is_ok_and(|url| {
            url.username().is_empty()
                && url.password().is_none()
                && !url
                    .fragment()
                    .is_some_and(|fragment| fragment_credential(fragment, &credential_pairs()))
        })
    };
    let links = |s: &str| {
        if s == own {
            Link::Own
        } else if !names_credential(s) {
            Link::Public
        } else if own_id.is_some()
            && crate::model::identity(s).ok().map(|(id, _, _)| id) == own_id
            && adds_nothing(s)
        {
            Link::Own
        } else {
            Link::Foreign
        }
    };
    let mut edits = Vec::new();
    collect_edits(value, &links, &mut Vec::new(), &mut edits);
    if edits.is_empty() {
        return false;
    }
    let json = TypeId::of::<T>() == TypeId::of::<serde_json::Value>();
    let mut depths: HashMap<Vec<ShapeStep>, Option<usize>> = HashMap::new();
    let mut tree = EditNode::default();
    for edit in edits {
        match edit.action {
            EditAction::Replace(text) => tree.insert(edit.path, Action::Replace(text)),
            EditAction::Remove => {
                if edit.path.is_empty() {
                    tree.insert(
                        edit.path,
                        Action::Replace(serde_json::Value::String(own.to_owned())),
                    );
                    continue;
                }
                let shape = edit
                    .path
                    .iter()
                    .map(|step| match step {
                        Step::Key(key) => ShapeStep::Key(key.clone()),
                        Step::Index(_) => ShapeStep::Index,
                    })
                    .collect::<Vec<_>>();
                let depth = if json {
                    Some(edit.path.len())
                } else {
                    *depths.entry(shape).or_insert_with(|| {
                        (1..=edit.path.len()).rev().find(|depth| {
                            let mut candidate = value.clone();
                            remove(&mut candidate, &edit.path[..*depth]);
                            serde_json::from_value::<T>(candidate).is_ok()
                        })
                    })
                };
                match depth {
                    Some(depth) => tree.insert(edit.path[..depth].to_vec(), Action::Remove),
                    None => tree.insert(
                        edit.path,
                        Action::Replace(serde_json::Value::String(own.to_owned())),
                    ),
                }
            }
        }
    }
    let kept = apply_edits(value, &tree);
    debug_assert!(kept);
    debug_assert!(serde_json::from_value::<T>(value.clone()).is_ok());
    true
}

/// [`strip`] over what is stored of `doc`, and over its episodes, stored beside it: the last step
/// before a document is written. What is never stored (its container, its alias candidates and
/// the like) stays as it was.
pub fn strip_document(doc: &mut crate::model::ResourceMeta, own: &str) -> anyhow::Result<()> {
    if let Some(episodes) = &mut doc.episodes {
        let mut value = serde_json::to_value(&*episodes)?;
        if strip::<Vec<crate::episodes::Episode>>(&mut value, own) {
            *episodes = serde_json::from_value(value)?;
        }
    }
    let mut value = serde_json::to_value(&*doc)?;
    if strip::<crate::model::ResourceMeta>(&mut value, own) {
        let stored: crate::model::ResourceMeta = serde_json::from_value(value)?;
        *doc = crate::model::ResourceMeta {
            container: doc.container.take(),
            alias_candidates: std::mem::take(&mut doc.alias_candidates),
            event_spellings: std::mem::take(&mut doc.event_spellings),
            http_status: doc.http_status,
            withheld: doc.withheld,
            shape_only: doc.shape_only,
            unread_item: doc.unread_item,
            refresh_by: doc.refresh_by,
            backoff: doc.backoff,
            backing: doc.backing,
            source_root: doc.source_root.take(),
            episode_page: doc.episode_page.take(),
            episode_item: doc.episode_item,
            episodes: doc.episodes.take(),
            episodes_older: doc.episodes_older,
            episodes_cut: doc.episodes_cut,
            episodes_oldest_first: doc.episodes_oldest_first,
            episodes_channel: std::mem::take(&mut doc.episodes_channel),
            ..stored
        };
    }
    Ok(())
}

/// Whether `s`, a string as a document or a row stores it, is a link that carries a credential:
/// read as written, a scheme-relative one (`//host/p`) on `https:`, a `webcal:` one with or
/// without its `//`. What a URL parser drops (control characters and spaces around it, a tab or
/// newline anywhere, in the scheme too) is dropped first.
pub fn names_credential(s: &str) -> bool {
    let s: String = s
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let s = s.as_str();
    let url = match s.strip_prefix("//") {
        Some(rest) => Url::parse(&format!("https://{rest}")),
        None => Url::parse(s),
    };
    url.is_ok_and(|url| {
        (url.has_host() || matches!(url.scheme(), "webcal" | "webcals")) && is_capability_url(&url)
    })
}

/// A text as a URL parser reads it, without its tabs and line breaks, and for each byte left
/// whether one stood before it.
struct NormalizedText {
    text: String,
    boundaries: Vec<bool>,
}

fn normalize_text(s: &str) -> NormalizedText {
    let mut n = NormalizedText {
        text: String::with_capacity(s.len()),
        boundaries: Vec::with_capacity(s.len()),
    };
    let mut boundary = false;
    for c in s.chars() {
        if matches!(c, '\t' | '\n' | '\r') {
            boundary = true;
            continue;
        }
        n.text.push(c);
        n.boundaries.push(boundary);
        n.boundaries.resize(n.text.len(), false);
        boundary = false;
    }
    n
}

fn scheme_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'/')
}

fn scheme_slashes(bytes: &[u8], boundaries: &[bool], at: usize) -> bool {
    if at == 0 || !bytes[at..].starts_with(b"//") || bytes[at - 1] != b':' {
        return false;
    }
    ["http", "https", "webcal", "webcals"].iter().any(|name| {
        let colon = at - 1;
        colon >= name.len() && {
            let start = colon - name.len();
            &bytes[start..colon] == name.as_bytes()
                && (start == 0 || boundaries[start] || !scheme_char(bytes[start - 1]))
        }
    })
}

fn link_starts<'a>(
    bytes: &'a [u8],
    boundaries: &'a [bool],
    start: usize,
    end: usize,
) -> impl Iterator<Item = usize> + 'a {
    (start..end).filter(|&at| {
        ["//", "http:", "https:", "webcal:", "webcals:"]
            .iter()
            .any(|prefix| bytes[at..].starts_with(prefix.as_bytes()))
            && (at == 0 || boundaries[at] || !scheme_char(bytes[at - 1]))
            && !scheme_slashes(bytes, boundaries, at)
    })
}

/// The most link starts [`contains_credential`] reads in one string; a string with more is taken
/// to hold a credential (its UID gets a stand-in), so a hostile one costs no more than that.
const LINK_STARTS: usize = 16;

/// Whether `s` holds a link that carries a credential ([`names_credential`]): `s` as a whole, or
/// a link that starts inside it at `//` or an `http`, `https`, `webcal` or `webcals` scheme after a
/// character no scheme holds (a Nostr calendar's `kind:author:https://…`, a name such as
/// `Meetup https://…`), up to a space.
pub fn contains_credential(s: &str) -> bool {
    if names_credential(s) {
        return true;
    }
    let normalized = normalize_text(s);
    let lower = normalized.text.to_ascii_lowercase();
    for (read, at) in
        link_starts(lower.as_bytes(), &normalized.boundaries, 0, lower.len()).enumerate()
    {
        if read == LINK_STARTS {
            return true;
        }
        if names_credential(normalized.text[at..].split(' ').next().unwrap_or_default()) {
            return true;
        }
    }
    false
}

/// Whether an HTTP `Link` header (`<…>; rel=…, <…>`) names a link that carries a credential; a
/// relative one is read against `base`.
pub fn link_header_names_capability(header: &str, base: &str) -> bool {
    let base = Url::parse(base).ok();
    header
        .split('<')
        .skip(1)
        .filter_map(|part| part.split_once('>').map(|(target, _)| target))
        .any(|target| {
            match &base {
                Some(base) => base.join(target),
                None => Url::parse(target),
            }
            .is_ok_and(|url| is_capability_url(&url))
        })
}

/// A step into a JSON value.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Key(String),
    Index(usize),
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum ShapeStep {
    Key(String),
    Index,
}

struct Edit {
    path: Vec<Step>,
    action: EditAction,
}

enum EditAction {
    Remove,
    Replace(serde_json::Value),
}

/// What a link is to the document that names it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    /// The link the resource is read by, in a spelling [`strip`] keeps.
    Own,
    /// It carries no credential.
    Public,
    /// It carries a credential, and is not the resource's own.
    Foreign,
}

enum TextAction {
    Keep,
    Remove,
    Replace(String),
}

enum Action {
    Remove,
    Replace(serde_json::Value),
}

#[derive(Default)]
struct EditNode {
    action: Option<Action>,
    children: BTreeMap<Step, EditNode>,
}

impl EditNode {
    fn insert(&mut self, path: Vec<Step>, action: Action) {
        let mut node = self;
        for step in path {
            node = node.children.entry(step).or_default();
        }
        node.action = Some(action);
    }
}

fn collect_edits(
    value: &serde_json::Value,
    links: &impl Fn(&str) -> Link,
    path: &mut Vec<Step>,
    edits: &mut Vec<Edit>,
) {
    use serde_json::Value;
    match value {
        Value::String(s) => {
            let action = match scrub_text(s, links) {
                TextAction::Keep => None,
                TextAction::Remove => Some(EditAction::Remove),
                TextAction::Replace(text) => {
                    Some(EditAction::Replace(serde_json::Value::String(text)))
                }
            };
            if let Some(action) = action {
                edits.push(Edit {
                    path: path.clone(),
                    action,
                });
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                path.push(Step::Index(i));
                collect_edits(item, links, path, edits);
                path.pop();
            }
        }
        Value::Object(fields) => {
            let first = edits.len();
            for (key, field) in fields {
                path.push(Step::Key(key.clone()));
                collect_edits(field, links, path, edits);
                path.pop();
            }
            let mut text_path = path.clone();
            text_path.push(Step::Key("text".into()));
            if fields.contains_key("entities")
                && edits[first..].iter().any(|edit| {
                    edit.path == text_path && matches!(edit.action, EditAction::Replace(_))
                })
            {
                let mut entities = path.clone();
                entities.push(Step::Key("entities".into()));
                edits.push(Edit {
                    path: entities,
                    action: EditAction::Replace(serde_json::json!([])),
                });
            }
        }
        _ => {}
    }
}

/// Whether the link start at `at` begins a link of its own: the first of its word, or one that
/// follows what a list or a bracket puts between two links. Any other start is a part of the link
/// before it (`?next=https://…`).
fn begins_link(text: &str, at: usize) -> bool {
    at.checked_sub(1)
        .map(|before| text.as_bytes()[before])
        .is_none_or(|b| !b.is_ascii() || b" \t\r\n,;|()[]{}<>\"'".contains(&b))
}

/// Whether `link` goes: a foreign one, or a public one with a foreign one inside. `inner`: where
/// the links inside it start; one with more than [`LINK_STARTS`] is taken to hold a credential.
fn foreign_link(link: &str, inner: &[usize], links: &impl Fn(&str) -> Link) -> bool {
    match links(link) {
        Link::Own => false,
        Link::Foreign => true,
        Link::Public => {
            inner.len() > LINK_STARTS || inner.iter().any(|&at| links(&link[at..]) == Link::Foreign)
        }
    }
}

/// Whether what a text puts around a link closes `link`: it does not go on in the next line.
fn closed(link: &str) -> bool {
    link.ends_with([')', ']', '}', '>', '"', '\'', '|', ',', ';'])
}

/// Whether `link`, which ends its line, reads as if it went on with `word`, the first of the next
/// line: `word` starts with what stands inside a link, or `link` stops before its host or inside
/// a parameter. A site with a mail address, a handle or a sentence below it does not.
fn goes_on(link: &str, word: &str) -> bool {
    let site = Url::parse(link).is_ok_and(|u| u.host_str().is_some_and(|h| h.contains('.')));
    let parameter = link
        .find(['?', '#'])
        .and_then(|query| link[query..].rsplit(['?', '#', '&', ';']).next())
        .is_some_and(|last| {
            last.split_once('=')
                .is_none_or(|(_, value)| value.is_empty())
        });
    word.starts_with(['?', '&', '=', ';', '#', ':']) || !site || parameter
}

/// Where the first word of the line after the one that ends at `end` ends; `None` after a blank
/// line, or when that line starts with a space or its first word holds the next link (which starts
/// at `next_link`).
fn next_line_word(s: &str, end: usize, next_link: Option<usize>) -> Option<usize> {
    let word = end + s[end..].find(|c| !matches!(c, '\t' | '\r' | '\n'))?;
    let blank = s[end..word].matches('\n').count() > 1;
    if word == end || blank || s[word..].starts_with(' ') {
        return None;
    }
    let word_end = word
        + s[word..]
            .find([' ', '\t', '\r', '\n'])
            .unwrap_or(s.len() - word);
    let holds_link = next_link.is_some_and(|at| at < word_end && begins_link(s, at));
    (!holds_link).then_some(word_end)
}

/// `s` without the foreign links in it; `None` when it has none. A link ends at a space or a line
/// break. One that goes and ends its line takes the first word of the next line along, which may
/// be its own second half; so does one that is foreign only with that word ([`goes_on`]).
fn redact(s: &str, links: &impl Fn(&str) -> Link) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    let boundaries = vec![false; s.len()];
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut starts: Vec<usize> = Vec::new();
    let mut all = link_starts(lower.as_bytes(), &boundaries, 0, s.len()).peekable();
    while let Some(first) = all.next() {
        if spans.last().is_some_and(|&(_, end)| first < end) {
            continue;
        }
        let end = first
            + s[first..]
                .find([' ', '\t', '\r', '\n'])
                .unwrap_or(s.len() - first);
        starts.clear();
        starts.push(first);
        while let Some(at) = all.next_if(|&at| at < end) {
            starts.push(at);
        }
        let below = next_line_word(s, end, all.peek().copied());
        let found = spans.len();
        let mut at = 0;
        while at < starts.len() {
            let start = starts[at];
            let next = (at + 1..starts.len())
                .find(|&i| begins_link(s, starts[i]))
                .unwrap_or(starts.len());
            let inner: Vec<usize> = starts[at + 1..next].iter().map(|i| i - start).collect();
            at = next;
            if let Some(&stop) = starts.get(next) {
                // What separates it from the next link stays.
                let link = &s[start..stop];
                let link = link.strip_suffix(|_: char| true).unwrap_or(link);
                if foreign_link(link, &inner, links) {
                    spans.push((start, start + link.len()));
                }
                continue;
            }
            let link = &s[start..end];
            let below = below.filter(|_| !closed(link));
            if foreign_link(link, &inner, links) {
                spans.push((start, below.unwrap_or(end)));
            } else if let Some(below) = below {
                let word = s[end..below].trim_start_matches(['\t', '\r', '\n']);
                if links(link) != Link::Own
                    && goes_on(link, word)
                    && foreign_link(&format!("{link}{word}"), &inner, links)
                {
                    spans.push((start, below));
                }
            }
        }
        // Links that carry one only when read as the single link a URL parser makes of them.
        if spans.len() == found && links(&s[first..end]) == Link::Foreign {
            spans.push((first, end));
        }
    }
    if spans.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut cursor = 0;
    for (start, end) in spans {
        out.push_str(&s[cursor..start]);
        if s[start..end].contains('\n') && !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        cursor = end + usize::from(s[end..].starts_with(' '));
    }
    out.push_str(&s[cursor..]);
    Some(out)
}

/// How often [`scrub_text`] reads a text again after taking links out of it.
const TEXT_PASSES: usize = 4;

/// What a stored string becomes. A string that is one link stays or goes whole; from a longer
/// text only the links go. One that starts with a link, holds no other and reads as a foreign link
/// as a whole (`https://…/?q=a b&token=…`) goes whole too.
fn scrub_text(s: &str, links: &impl Fn(&str) -> Link) -> TextAction {
    let whole = links(s);
    if whole == Link::Own {
        return TextAction::Keep;
    }
    if whole == Link::Foreign {
        let lower = s.to_ascii_lowercase();
        let several = link_starts(lower.as_bytes(), &vec![false; s.len()], 0, s.len())
            .filter(|&at| begins_link(s, at))
            .nth(1)
            .is_some();
        if !several && (!s.trim().contains([' ', '\t', '\r', '\n']) || redact(s, links).is_none()) {
            return TextAction::Remove;
        }
    }
    let mut text = None;
    for _ in 0..TEXT_PASSES {
        match redact(text.as_deref().unwrap_or(s), links) {
            Some(shorter) => text = Some(shorter),
            None => {
                return match text {
                    None => TextAction::Keep,
                    Some(text) if text.trim().is_empty() => TextAction::Remove,
                    Some(text) => TextAction::Replace(text),
                }
            }
        }
    }
    TextAction::Remove
}

fn apply_edits(value: &mut serde_json::Value, edits: &EditNode) -> bool {
    use serde_json::Value;
    if let Some(action) = &edits.action {
        match action {
            Action::Remove => return false,
            Action::Replace(replacement) => {
                *value = replacement.clone();
                return true;
            }
        }
    }
    match value {
        Value::Object(fields) => {
            for (key, edit) in &edits.children {
                let Step::Key(key) = key else { continue };
                let remove = fields
                    .get_mut(key)
                    .is_some_and(|field| !apply_edits(field, edit));
                if remove {
                    fields.remove(key);
                }
            }
        }
        Value::Array(items) => {
            let mut at = 0;
            items.retain_mut(|item| {
                let edit = edits.children.get(&Step::Index(at));
                at += 1;
                edit.is_none_or(|edit| apply_edits(item, edit))
            });
        }
        _ => {}
    }
    true
}

/// Remove what `path` leads to from the object or list that holds it.
fn remove(value: &mut serde_json::Value, path: &[Step]) {
    let Some((last, parent)) = path.split_last() else {
        return;
    };
    let parent = parent.iter().try_fold(value, |v, step| match step {
        Step::Key(key) => v.get_mut(key.as_str()),
        Step::Index(i) => v.get_mut(*i),
    });
    match (parent, last) {
        (Some(serde_json::Value::Object(fields)), Step::Key(key)) => {
            fields.remove(key);
        }
        (Some(serde_json::Value::Array(items)), Step::Index(i)) if *i < items.len() => {
            items.remove(*i);
        }
        _ => {}
    }
}

/// Whether `url` carries a credential, or names a link that does in one of its query values (an
/// oEmbed endpoint's `url=`).
pub fn names_capability(url: &Url) -> bool {
    is_capability_url(url)
        || url
            .query_pairs()
            .any(|(_, value)| Url::parse(&value).is_ok_and(|named| is_capability_url(&named)))
}

/// A calendar provider's share path whose own segment is the secret. Nextcloud's may sit below a
/// prefix (`/index.php/apps/…`, an install in a sub-path).
fn secret_share(host: &str, path: &str) -> bool {
    let on = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    // What follows `marker` in `path`: the secret, when not empty.
    let after = |marker: &str| {
        path.find(marker)
            .is_some_and(|at| !path[at + marker.len()..].is_empty())
    };
    ((on("outlook.office365.com") || on("outlook.live.com"))
        && (path.starts_with("/owa/calendar/") || path.starts_with("/owa/0/calendar/")))
        || (on("icloud.com") && path.contains("/published/"))
        || (on("google.com") && path.starts_with("/calendar/ical/") && path.contains("/private-"))
        || after("/remote.php/dav/public-calendars/")
        || after("/apps/calendar/p/")
        || after("/apps/calendar/embed/")
        || (on("proton.me") && path.starts_with("/api/calendar/v1/url/"))
        || (host == "calendar.proton.me" && path.starts_with("/share/"))
}

/// This thread's CPU time, for a test's bound on the cost of a hostile input: it holds under any
/// load on the machine, where a wall-clock bound does not.
#[cfg(test)]
pub(crate) fn thread_cpu_time() -> std::time::Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` writes only the `timespec` it is given.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
    assert_eq!(
        rc, 0,
        "clock_gettime failed: a bound on it would hold nothing"
    );
    std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A credential key in a form-encoded fragment (an OAuth callback's `#access_token=`) counts too.
    #[test]
    fn a_credential_key_in_the_fragment_is_one_too() {
        assert!(is_capability(
            "https://example.org/cb#access_token=x&state=y"
        ));
        assert!(is_capability("https://example.org/cb#Token=x"));
        assert!(!is_capability("https://example.org/page#section-token"));
        assert!(!is_capability("https://example.org/page#t=10"));
        // A hash router's route keeps its own query after the `?`.
        assert!(is_capability("https://app.example/#/reset?token=x"));
        assert!(!is_capability("https://app.example/#/reset?step=2"));
        // An OAuth answer after a route, and a route's matrix parameters.
        assert!(is_capability("https://app.example/#/cb#access_token=x"));
        assert!(is_capability("https://app.example/#/reset;token=x"));
        assert!(!is_capability("https://app.example/#/reset;step=2"));
        // An OAuth answer read by an old hash router: its keys start with the route's `/` or `#!/`.
        assert!(is_capability(
            "https://app.example/#/access_token=x&token_type=Bearer"
        ));
        assert!(is_capability("https://app.example/#!/access_token=x"));
        assert!(!is_capability("https://app.example/#/home"));
        assert!(!is_capability("https://app.example/#!/home"));
        // OpenID Connect's sign-in answer and a refresh token.
        assert!(is_capability("https://app.example/cb#id_token=x"));
        assert!(is_capability("https://app.example/cb?refresh_token=x"));
        // A plain anchor is a place in the page, not a credential.
        for anchor in ["#Key", "#token", "#auth", "#key="] {
            let url = format!("https://en.wikipedia.org/wiki/Lock_and_key{anchor}");
            assert!(!is_capability(&url), "{url}");
        }
    }

    /// Bearer names are credentials (`connect.sid` folded like every key, an `Authorization` or
    /// JWT ending a longer key too); `sid` and `session` with an opaque value are, with a record's
    /// number they are not; a public list's page cursor is not.
    #[test]
    fn session_and_bearer_names_are_credential_keys() {
        for key in [
            "authorization",
            "Authorization",
            "x-authorization",
            "jwt",
            "access_jwt",
            "connect.sid",
            "connect_sid",
        ] {
            assert!(credential_key(key), "{key}");
            assert!(credential_pair(key, "1"), "{key}");
        }
        for key in ["sid", "SID", "session", "Session"] {
            assert!(!credential_key(key), "{key}");
            for secret in [
                "s3cr3tS3ssionValue",
                "abc123def456",
                "s%3AAbC1-dEf2.gHi3",
                "QmFzZTY0VG9rZW5BQkM",
                "AbCdEfGhIjKlMnOp",
            ] {
                assert!(credential_pair(key, secret), "{key}={secret}");
            }
            for public in [
                "3243128",
                "12",
                "1",
                "keynote",
                "plenary-session-day-two",
                "12345678901234567890",
                "a1b2c3",
                "keynote2025",
                "abc123def45",
                "Plenary-Session-Day",
                "AbCdEfGhIjKlMnO",
            ] {
                assert!(!credential_pair(key, public), "{key}={public}");
            }
        }
        for key in
            PUBLIC_KEYS
                .iter()
                .copied()
                .chain(["side", "inside", "possession", "sessions", "said"])
        {
            assert!(!credential_pair(key, "s3cr3tS3ssionValue"), "{key}");
        }
        // A session ID in the fragment counts too; a numbered one does not.
        assert!(is_capability("https://app.example/#sid=s3cr3tS3ssionValue"));
        assert!(!is_capability("https://app.example/#session=12"));
        assert!(is_capability(
            "https://shop.example/cart?session=abc123def456"
        ));
        assert!(!is_capability(
            "https://conference.example/programme?session=keynote2025"
        ));
    }
    #[test]
    fn a_credential_key_is_matched_whole_after_decoding() {
        for flagged in [
            "https://example.org/feed.ics?TOKEN=x",
            "https://example.org/feed.ics?a=1&api%5Fkey=x",
            "https://example.org/feed.ics?X-Amz-Signature=x",
            "webcal://example.org/feed.ics?sig=x",
            "https://user:pass@example.org/feed.ics",
            "https://TOKEN@example.org/feed.ics",
            "https://:pass@example.org/feed.ics",
        ] {
            assert!(is_capability(flagged), "{flagged}");
        }
        for plain in [
            "https://example.org/feed.ics?key_art=1",
            "https://example.org/feed.ics?monkey=1",
            "https://example.org/token/feed.ics",
            "https://example.org/feed.ics?q=token",
            "mailto:someone@example.org",
            "ssh://git@codeberg.org/x/y.git",
            "git+ssh://git@github.com/x/y.git",
            "https://example.org/apps/calendar/p/",
            "nostr:npub1example",
            "not a url",
        ] {
            assert!(!is_capability(plain), "{plain}");
        }
    }

    /// The store guard keeps only the resource's own link as it is written: another spelling of it
    /// that carries a credential (a fragment, a password) goes, and so does a URL written without
    /// its `//`.
    #[test]
    fn the_store_guard_keeps_only_the_own_link_as_written() {
        let mut value = serde_json::json!({
            "url": "https://s.example/p",
            "image": "https://s.example/p#access_token=SECRET",
            "logo": "https://u:SECRET@s.example/p",
            "author": "https:cdn.example/profile?token=SECRET",
            "kept": "https://s.example/p",
        });
        assert!(strip::<serde_json::Value>(
            &mut value,
            "https://s.example/p"
        ));
        assert_eq!(
            value,
            serde_json::json!({"url": "https://s.example/p", "kept": "https://s.example/p"})
        );
        // An own link that carries a credential is kept in a spelling that adds nothing to it.
        let own = "https://cal.example/feed.ics?token=OWN";
        let mut value = serde_json::json!({
            "url": own,
            "feed": "https://CAL.example/feed.ics?token=OWN",
            "port": "https://cal.example:443/feed.ics?token=OWN",
        });
        assert!(!strip::<serde_json::Value>(&mut value, own));
    }
    /// A key a credential's stem ends (`client_secret`, `X-Api-Key`, `session_id`) goes from a
    /// document as an exact key does, in the query and in the fragment; a public list's page
    /// cursor and a word that only holds a stem stay.
    #[test]
    fn the_store_guard_drops_a_key_a_credential_stem_ends() {
        let own = "https://s.example/p";
        let kept = serde_json::json!({
            "url": own,
            "page": "https://www.example/v?pageToken=CAo",
            "next": "https://www.example/v?nextPageToken=CAo",
            "word": "https://www.example/s?keyword=token",
            "tokens": "https://www.example/s?tokens=3",
        });
        let mut value = kept.clone();
        for (field, link) in [
            ("a", "https://api.example/x?client_secret=SECRET"),
            ("b", "https://api.example/x?X-Api-Key=SECRET"),
            ("c", "https://api.example/x?access.key=SECRET"),
            ("d", "https://shop.example/cart?session_id=SECRET"),
            ("e", "https://git.example/p?private_token=SECRET"),
            ("f", "https://app.example/cb#oauth_token=SECRET"),
            ("g", "https://app.example/#/cb?auth_token=SECRET"),
        ] {
            value[field] = link.into();
        }
        assert!(strip::<serde_json::Value>(&mut value, own));
        assert_eq!(value, kept);
    }
    /// A spelling of the own link that adds a credential to the one it carries (a fragment key,
    /// user info) is not the own link: it goes, while the own link as written stays.
    #[test]
    fn a_spelling_of_the_own_link_that_adds_a_credential_goes() {
        let own = "https://cal.example/feed.ics?token=OWN";
        for added in [
            "https://cal.example/feed.ics?token=OWN#access_token=OTHER",
            "https://u:OTHER@cal.example/feed.ics?token=OWN",
            "https://OTHER@cal.example/feed.ics?token=OWN#id_token=OTHER",
        ] {
            let mut value = serde_json::json!({"url": own, "feed": added, "kept": own});
            assert!(strip::<serde_json::Value>(&mut value, own), "{added}");
            assert_eq!(
                value,
                serde_json::json!({"url": own, "kept": own}),
                "{added}"
            );
        }
        // An own link whose credential is in its fragment keeps its own spelling only.
        let own = "https://app.example/cb#access_token=OWN";
        let mut value = serde_json::json!({
            "url": own,
            "other": "https://app.example/cb#access_token=OTHER",
        });
        assert!(strip::<serde_json::Value>(&mut value, own));
        assert_eq!(value, serde_json::json!({"url": own}));
    }
    /// A query read as `;`-separated parameters counts too (`?x=1;token=…`), and so do a
    /// scheme-relative link and a `webcal:` one written without `//` where a document stores them.
    #[test]
    fn semicolon_queries_and_links_without_a_scheme_or_slashes_count() {
        assert!(is_capability(
            "https://events.example/feed?x=1;token=SECRET"
        ));
        assert!(is_capability(
            "https://events.example/feed?Token=SECRET;x=1"
        ));
        assert!(!is_capability("https://events.example/feed?x=1;y=2"));
        let own = "https://own.example/p";
        for stored in [
            "//cdn.example/x?token=SECRET",
            "webcal:cal.example/feed.ics?token=SECRET",
        ] {
            let mut value = serde_json::json!({"url": own, "website": stored});
            assert!(strip::<serde_json::Value>(&mut value, own), "{stored}");
            assert!(!value.to_string().contains("SECRET"), "{value}");
        }
        let mut value = serde_json::json!({"url": own, "website": "//cdn.example/x?size=2"});
        assert!(!strip::<serde_json::Value>(&mut value, own));
    }
    /// A `webcal:` or `webcals:` link without its `//` is read as the one with it: its user info,
    /// its query and a provider's secret share path count, and a public feed is none.
    #[test]
    fn a_calendar_link_without_slashes_is_read_as_one_with_them() {
        let probes: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/capability_urls.json")).unwrap();
        let mut read = 0;
        for (list, credential) in [("providers", true), ("public", false)] {
            for probe in probes[list].as_array().unwrap() {
                let Some((_, rest)) = probe.as_str().unwrap().split_once("://") else {
                    continue;
                };
                for link in [format!("webcal:{rest}"), format!("webcals:{rest}")] {
                    let shown = link.replace("SECRET", "…");
                    assert_eq!(is_capability(&link), credential, "{shown}");
                    assert_eq!(names_credential(&link), credential, "{shown}");
                    read += 1;
                }
            }
        }
        assert!(read > 40, "{read}");
        for flagged in [
            "webcal:user:pass@cal.example/feed.ics",
            "webcals:TOKEN@cal.example/feed.ics",
            "webcal:/cal.example/feed.ics?token=x",
            "webcal:cal.example/feed.ics?token=x",
        ] {
            assert!(is_capability(flagged), "{flagged}");
        }
        for plain in [
            "webcal:cal.example/feed.ics",
            "webcals:cal.example/feed.ics?lang=en",
            "webcal:",
        ] {
            assert!(!is_capability(plain), "{plain}");
        }
    }
    /// An OAuth sign-in's one-time code counts under its own names, and as `code` beside a `state`
    /// in the same query or fragment; `code` or `state` alone, or one of them empty, does not.
    #[test]
    fn an_oauth_answer_s_code_is_a_credential() {
        for flagged in [
            "https://app.example/cb?authorization_code=x",
            "https://app.example/cb?oauth_code=x",
            "https://app.example/cb?code=x&state=y",
            "https://app.example/cb?State=y&scope=read&Code=x",
            "https://app.example/cb?code=x;state=y",
            "https://app.example/cb#code=x&state=y",
            "https://app.example/#/cb?state=y&code=x",
        ] {
            assert!(is_capability(flagged), "{flagged}");
            assert!(names_credential(flagged), "{flagged}");
        }
        for plain in [
            "https://shop.example/sale?code=SPRING",
            "https://example.org/map?state=NY",
            "https://example.org/map?code=&state=NY",
            "https://example.org/map?country_code=US&state=NY",
            "https://example.org/map?zip_code=10001&state=NY",
            "https://example.org/map?state=NY#code=x",
        ] {
            assert!(!is_capability(plain), "{plain}");
        }
    }
    /// A tab or newline a URL parser drops (inside the scheme, too) does not hide a link.
    #[test]
    fn a_tab_or_newline_inside_a_link_hides_nothing() {
        for stored in [
            "web\tcal:cal.example/feed.ics?token=SECRET",
            "webcal:\ncal.example/feed.ics?token=SECRET",
            "\u{1}https://cdn.example/x?token=SECRET",
        ] {
            assert!(names_credential(stored), "{stored:?}");
        }
        assert!(!names_credential("web\tcal:cal.example/feed.ics?x=1"));
    }
    /// A link that carries a credential counts wherever it starts in a string: a Nostr calendar
    /// UID (`kind:author:d-tag`) or a name made of a word and an id.
    #[test]
    fn a_link_inside_a_string_counts_wherever_it_starts() {
        for s in [
            "31923:abc123:https://cal.example/item?token=SECRET",
            "Meetup https://cal.example/e?token=SECRET",
            "31923:abc123://cal.example/item?token=SECRET",
        ] {
            assert!(contains_credential(s), "{s}");
        }
        for s in ["31923:abc123:plain-id", "event-7@cal.example", "Meetup 7"] {
            assert!(!contains_credential(s), "{s}");
        }
    }
    /// A link with a space in its path still counts as a whole string.
    #[test]
    fn a_spaced_link_counts_as_a_whole() {
        assert!(contains_credential(
            "https://cal.example/Team Calendar/e?token=SECRET"
        ));
    }
    /// A long hostile string (many link starts, a long fragment) is read in bounded time.
    #[test]
    fn hostile_strings_are_read_quickly() {
        let started = thread_cpu_time();
        let many_starts = format!("{}x?token=SECRET", "://".repeat(21_000));
        assert!(contains_credential(&many_starts));
        let long_fragment = format!("https://h.example/#{}", "?".repeat(60_000));
        assert!(!contains_credential(&long_fragment));
        assert!(!is_capability(&long_fragment));
        // Sixteen link starts, each with a fragment of separators before an `=`.
        let separators = format!(
            "{}{}",
            "https://h.example/#?".repeat(8),
            format!("{}=x", "?".repeat(62)).repeat(15)
        );
        for _ in 0..1000 {
            assert!(!contains_credential(&separators));
        }
        // Linear: about a second of CPU time in a test build, against tens of seconds for a
        // scan per suffix.
        let used = thread_cpu_time() - started;
        assert!(used < std::time::Duration::from_secs(5), "{used:?}");
    }
    /// A fragment key's percent-encoded `/` or `!` prefix (`#%2Faccess_token=…`) is trimmed as a
    /// written one is.
    #[test]
    fn an_encoded_router_prefix_hides_no_fragment_key() {
        assert!(is_capability(
            "https://example.org/cb#%2Faccess_token=SECRET"
        ));
        assert!(is_capability(
            "https://example.org/cb#%21%2Faccess_token=SECRET"
        ));
        assert!(!is_capability("https://example.org/cb#%2Fsection"));
    }

    #[test]
    fn text_keeps_its_words_but_not_a_credential_link() {
        let notes = (0..20)
            .map(|n| format!("Note {n}: https://public.example.org/{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        let late = format!("{notes} https://cal.example.org/late?token=made-up tail");
        let late_kept = format!("{notes} tail");
        let comma = (0..20)
            .map(|n| format!("https://public.example.org/{n}"))
            .collect::<Vec<_>>()
            .join(",");
        let multiline = "Join\r\nhttps://cal.example.org/multiline?token=made-up for details";
        assert!(contains_credential(multiline));
        let mut value = serde_json::json!({
            "description": "Join https://cal.example.org/feed?token=made-up for details",
            "notes": notes,
            "late": late,
            "comma": comma,
            "multiline": multiline,
            "plain_newline": "hello\n world",
            "after_newline": "Join https://cal.example.org/feed?token=made-up \nfor details",
            "nested_token": "Join https://example.org/?next=http:foo&token=made-up tail",
            "nested_oauth": "Join https://app.example/cb?code=x&next=https://public.example/&state=y tail",
            "nostr": "31923:abc123://cal.example.org/item?token=made-up",
            "adjacent": "https://cal.example.org/feed?token=made-up,https://public.example.org/kept",
        });
        assert!(strip::<serde_json::Value>(
            &mut value,
            "https://own.example.org/page"
        ));
        assert_eq!(
            value,
            serde_json::json!({
                "description": "Join for details",
                "notes": notes,
                "late": late_kept,
                "comma": comma,
                "multiline": "Join\r\nfor details",
                "plain_newline": "hello\n world",
                "after_newline": "Join \nfor details",
                "nested_token": "Join tail",
                "nested_oauth": "Join tail",
                "nostr": "31923:abc123:",
                "adjacent": ",https://public.example.org/kept",
            })
        );
        let mut root = serde_json::json!("https://cal.example.org/feed?token=made-up");
        assert!(strip::<serde_json::Value>(
            &mut root,
            "https://own.example.org/page"
        ));
        assert_eq!(root, "https://own.example.org/page");
        let mut split = serde_json::json!({
            "text": "Join https://example.org/?to\nken=made-up tail",
            "split_value": "Join https://example.org/?token=\nSECRET tail",
            "kept": "plain",
        });
        assert!(strip::<serde_json::Value>(
            &mut split,
            "https://own.example.org/page"
        ));
        assert_eq!(
            split,
            serde_json::json!({
                "text": "Join \ntail",
                "split_value": "Join \ntail",
                "kept": "plain",
            })
        );
    }

    /// A credential link that ends its line, as in most show notes, takes the first word of the
    /// next line along (it may be the link's own second half) and nothing more; before a blank
    /// line, not even that.
    #[test]
    fn a_credential_link_at_the_end_of_a_line_leaves_the_text_around_it() {
        let own = "https://own.example.org/page";
        for (text, kept) in [
            (
                "In this episode:\nhttps://cal.example.org/feed?token=made-up\nHosted by A and B.\nMore at https://public.example.org/a",
                "In this episode:\nby A and B.\nMore at https://public.example.org/a",
            ),
            (
                "Register: https://cal.example.org/feed?token=made-up\n\nHosted by A.",
                "Register: \n\nHosted by A.",
            ),
            (
                "Register: https://cal.example.org/feed?token=made-up\r\n\r\nHosted by A.",
                "Register: \r\n\r\nHosted by A.",
            ),
            (
                "https://cal.example.org/feed?token=made-up\nhttps://public.example.org/a\nhttps://public.example.org/b",
                "\nhttps://public.example.org/a\nhttps://public.example.org/b",
            ),
            (
                "https://cal.example.org/feed?token=made-up is the feed of A",
                "is the feed of A",
            ),
            (
                "See (https://cal.example.org/feed?token=made-up) or (https://public.example.org/a)",
                "See (or (https://public.example.org/a)",
            ),
            (
                "Go https://go.example.org/?to=https://cal.example.org/feed?token=made-up now",
                "Go now",
            ),
            ("Wrapped https://cal.example.org/feed?token=made-\nup end", "Wrapped \nend"),
            (
                "Register: https://cal.example.org/feed?token=made-up\nAgenda\nSpeakers\n#tag\nContact us",
                "Register: \n\nSpeakers\n#tag\nContact us",
            ),
            (
                "a https://cal.example.org/feed?token=made-up\n(https://public.example.org/a)",
                "a \n(https://public.example.org/a)",
            ),
            (
                "Zie (https://cal.example.org/feed?token=made-up)\nVolgende regel – één",
                "Zie (\nVolgende regel – één",
            ),
        ] {
            let mut value = serde_json::json!({"text": text});
            assert!(strip::<serde_json::Value>(&mut value, own), "{text}");
            assert_eq!(value, serde_json::json!({"text": kept}), "{text}");
        }
        // What stands below a public link is no part of it.
        for text in [
            "Web:\nhttps://show.example.org\nmail@show.example.org\nThanks",
            "Web: https://show.example.org\n@show",
            "Web: <https://show.example.org>\r\nmail@show.example.org",
            "Programme: https://conf.example.org/agenda?session=keynote\nRegistration opens at nine",
            "Substance: https://conf.example.org/s?sid=3243128\nAspirin",
            "\n\n é",
            "é//é\n",
            "",
        ] {
            let mut value = serde_json::json!({"text": text});
            assert!(!strip::<serde_json::Value>(&mut value, own), "{text}");
        }
        // A link that goes on in the next line is.
        for text in [
            "a https://made:\nup@cal.example.org/feed b",
            "a https://made-up@cal.\nexample.org/feed b",
            "a https://jane.example\n:made-up@cal.example.org/feed b",
            "a https://cal.example.org/feed\n?token=made-up b",
            "a https://cal.example.org/feed?x=1&\ntoken=made-up b",
            "a https://cal.example.org/feed?x=1&to\nken=made-up b",
        ] {
            let mut value = serde_json::json!({"text": text});
            assert!(strip::<serde_json::Value>(&mut value, own), "{text}");
            assert_eq!(value, serde_json::json!({"text": "a \nb"}), "{text}");
        }
        // A value that is one link goes whole.
        let mut value = serde_json::json!({"a": "ftp://made:up@cal.example.org/f", "b": 1});
        assert!(strip::<serde_json::Value>(&mut value, own));
        assert_eq!(value, serde_json::json!({"b": 1}));
    }

    /// The resource's own link stays whole, whatever links it holds; another link with a
    /// credential link inside goes whole, never cut in the middle.
    #[test]
    fn a_link_inside_a_link_never_cuts_it() {
        for own in [
            "https://go.example.org/?to=https://cal.example.org/feed?token=made-up",
            "https://go.example.org/in?token=OWN&next=https://cal.example.org/feed?token=made-up",
        ] {
            let kept = serde_json::json!({"url": own, "name": "Go"});
            let mut value = kept.clone();
            assert!(!strip::<serde_json::Value>(&mut value, own), "{own}");
            value["image"] =
                "https://img.example.org/?of=https://cdn.example.org/a.jpg?token=made-up".into();
            assert!(strip::<serde_json::Value>(&mut value, own));
            assert_eq!(value, kept);
        }
    }

    #[test]
    fn changing_post_text_clears_entity_offsets() {
        let mut doc = crate::model::ResourceMeta::new("https://own.example.org/post", "web", 0);
        doc.post = Some(crate::post::Post {
            text: "Join https://cal.example.org/feed?token=made-up https://public.example.org/kept"
                .into(),
            entities: vec![crate::post::Entity {
                kind: crate::post::EntityKind::Url,
                start: 63,
                end: 92,
                href: "https://public.example.org/kept".into(),
            }],
            ..Default::default()
        });
        crate::capability::strip_document(&mut doc, "https://own.example.org/post").unwrap();
        let post = doc.post.unwrap();
        assert!(!post.text.contains("made-up"));
        assert!(post.text.contains("https://public.example.org/kept"));
        assert!(post.entities.is_empty());
    }

    #[test]
    fn a_feed_of_long_credential_guids_is_scrubbed_in_one_pass() {
        let episodes = (0..crate::episodes::KEPT)
            .map(|n| {
                let prefix = format!("https://cal.example.org/feed?token=made-up-{n:04}-");
                crate::episodes::Episode {
                    id: None,
                    uri: format!("https://public.example.org/episode/{n}"),
                    aliases: Vec::new(),
                    name: None,
                    image: None,
                    published: None,
                    guid: format!("{prefix}{}", "x".repeat(2048 - prefix.len())),
                    stream: None,
                }
            })
            .collect::<Vec<_>>();
        let mut value = serde_json::to_value(episodes).unwrap();
        let started = thread_cpu_time();
        assert!(strip::<Vec<crate::episodes::Episode>>(
            &mut value,
            "https://own.example.org/feed"
        ));
        let used = thread_cpu_time() - started;
        eprintln!("scrubbing 1000 credential GUIDs of 2048 bytes took {used:?}");
        assert_eq!(value, serde_json::json!([]));
        assert!(used < std::time::Duration::from_secs(1), "{used:?}");
    }
}
