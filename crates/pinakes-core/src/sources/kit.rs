//! What the data sources share on top of `super`: the request a builder returns, the card a
//! parser returns (with its conversion to a resource document), the ids a record states (`Key`)
//! and derived links, and small readers for JSON values.
//!
//! Builders and parsers perform no I/O. A builder returns the `Request` to send; `fetch` sends it
//! through Egress and the status and body go to the matching parser. The sources that read one
//! record with one request are written this way; one that asks several things, sends a
//! credential or reads a page builds its `FetchOptions` and calls `Context::fetch` in `resolve`. A parser returns `Ok(None)`
//! when the service answers that the object does not exist, and an error for anything else it
//! cannot read (a malformed body, or an answer for a different object); rate limits and server
//! errors never reach it (`Context::fetch` turns them into `RetryLater`).
use super::Context;
use crate::{
    model::{LocationSource, ResourceMeta},
    resolver::egress::{FetchOptions, Fetched},
};
use anyhow::{bail, Result};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use std::{collections::BTreeMap, fmt};
use url::Url;

#[cfg(test)]
pub(crate) use super::fixture;
pub use super::{text, texts};
pub use crate::forms::{encode, plain, COMPONENT};

/// An `https` or `http` URL with a host and no port, user name or password, as given. A link
/// that names one of these is not the service's own link form.
pub fn web_url(value: &str) -> Option<Url> {
    let url = super::web_url(value)?;
    (url.port().is_none() && url.username().is_empty() && url.password().is_none()).then_some(url)
}

/// The web address a service gives for a fact or an image, as given: an `http` or `https` URL with
/// a host. Any other value is none.
pub fn web_address(value: &serde_json::Value) -> Option<String> {
    super::text(value).filter(|url| super::web_url(url).is_some())
}

/// The address of an image a card may hold (`Card::image`), as the URL parser writes it: an
/// `https` URL that `web_url` takes. Any other value a service gives for an image (an `http` or
/// `data:` URL, a path, other text) is no image.
pub fn image_url(value: &str) -> Option<String> {
    web_url(value)
        .filter(|url| url.scheme() == "https")
        .map(String::from)
}

/// A licence that lets anyone show a work's image, by what it asks in return. Each source
/// shows an image only under the ones its page in `docs/sources/` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageLicence {
    /// CC0: nothing.
    Cc0,
    /// The Public Domain Mark: nothing.
    PublicDomainMark,
    /// CC BY: a credit.
    By,
    /// CC BY with NC, ND or SA: a credit and those terms.
    ByWithTerms,
}

/// The licence a Creative Commons code or short name names, in the spellings the services give:
/// `cc0`, `cc-zero`, `CC0 1.0`; `Public Domain Mark 1.0`; `cc-by`, `cc-by-4.0`, `CC BY 4.0`;
/// `cc-by-nc`, `cc-by-nc-sa-4.0`, `CC BY-NC-SA 3.0`. Letter case does not matter. A version may
/// follow the name; what follows the version (a jurisdiction) is not read. `None` for every
/// other licence and for no licence.
pub fn image_licence(name: &str) -> Option<ImageLicence> {
    let name = name.trim().to_ascii_lowercase();
    let mut parts = name.split([' ', '-']);
    // The end of the name, or its version.
    let ends =
        |part: Option<&str>| part.is_none_or(|p| p.starts_with(|c: char| c.is_ascii_digit()));
    let licence = match (parts.next()?, parts.next()) {
        ("cc0", version) => return ends(version).then_some(ImageLicence::Cc0),
        ("cc", Some("zero")) => ImageLicence::Cc0,
        ("public", Some("domain")) if parts.next() == Some("mark") => {
            ImageLicence::PublicDomainMark
        }
        ("cc", Some("by")) => {
            let mut licence = ImageLicence::By;
            loop {
                match parts.next() {
                    Some("nc" | "nd" | "sa") => licence = ImageLicence::ByWithTerms,
                    version => return ends(version).then_some(licence),
                }
            }
        }
        _ => return None,
    };
    ends(parts.next()).then_some(licence)
}

/// One HTTP GET to an external API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub url: Url,
    /// The `Accept` header, when the API needs a specific one.
    pub accept: Option<&'static str>,
    /// Extra headers the service asks for, e.g. `AIC-User-Agent`. A request with extra headers
    /// never follows a redirect.
    pub headers: Vec<(&'static str, String)>,
    /// Content types the answer may have beyond the page set, e.g. `text/plain`.
    pub extra_types: &'static [&'static str],
    /// The largest answer taken, in place of the egress default (`FetchOptions::body_cap`).
    pub body_cap: Option<usize>,
}
impl Request {
    pub fn get(url: &str) -> Option<Self> {
        Some(Self {
            url: Url::parse(url).ok()?,
            accept: None,
            headers: vec![],
            extra_types: &[],
            body_cap: None,
        })
    }
    pub fn accept(mut self, accept: &'static str) -> Self {
        self.accept = Some(accept);
        self
    }
    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
    pub fn admit(mut self, types: &'static [&'static str]) -> Self {
        self.extra_types = types;
        self
    }
    /// Takes answers up to `bytes` (a larger one is refused), in place of the egress default.
    pub fn cap(mut self, bytes: usize) -> Self {
        self.body_cap = Some(bytes);
        self
    }
    /// The egress options of this request.
    pub fn options(&self) -> FetchOptions {
        FetchOptions {
            accept: Some(self.accept.unwrap_or("application/json").into()),
            headers: self.headers.clone(),
            extra_types: self.extra_types,
            body_cap: self.body_cap,
            ..Default::default()
        }
    }
}

/// Sends a request through the egress policy (`Context::fetch`).
pub async fn fetch(cx: &Context<'_>, request: &Request) -> Result<Fetched> {
    cx.fetch(request.url.as_str(), &request.options()).await
}

/// An id of the object that its record states, `{namespace}:{value}`, e.g.
/// `doi:10.5281/zenodo.1234567` or `wikidata:Q12418`: a fact of its card (`Card::into_doc`).
/// Only the namespaces its source declares its own (`Source::own_ids`) also join groups.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(String);
impl Key {
    pub fn new(namespace: &str, value: &str) -> Self {
        Self(format!("{namespace}:{value}"))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A namespace of a source's ids ([`Key`]) whose values join groups (`Source::own_ids`): the
/// service's own record of its own id. Every other id of the card stays a fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnId {
    /// A DOI the service issued itself: one under this prefix, in lower case and ending at a
    /// separator, e.g. `10.5281/zenodo.`. A DOI under another prefix (a publisher's, which the
    /// depositor typed) stays a fact.
    Doi(&'static str),
    /// The Wikidata item that the service's own record names for the object (`wikidata:Q…`).
    Wikidata,
}

/// A point, in degrees.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub lat: f64,
    pub lon: f64,
}
impl Point {
    /// A point inside the valid ranges, never (0, 0).
    pub fn new(lat: f64, lon: f64) -> Option<Self> {
        let ok = lat.is_finite()
            && lon.is_finite()
            && (-90.0..=90.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon)
            && (lat, lon) != (0.0, 0.0);
        ok.then_some(Self { lat, lon })
    }
}

/// A card as one source reads it, before it becomes a resource document.
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    /// A schema.org type (`Event`, `Dataset`, …) or a local one (`BitcoinBlock`, …).
    pub type_name: &'static str,
    /// The object's identifier, which every link form of it is an alias of, e.g.
    /// `usgs:us7000abcd` or `btc:block/0000…`.
    pub id: String,
    /// The object's page on the service.
    pub url: String,
    pub name: Option<String>,
    pub description: Option<String>,
    /// An image the licence lets us show.
    pub image: Option<String>,
    /// The audio a client can play (`model::Stream`): an episode's enclosure.
    pub stream: Option<crate::model::Stream>,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub point: Option<Point>,
    /// The credit or licence the source asks us to show, e.g. "CC BY 4.0".
    pub attribution: Option<String>,
    /// Source-specific values (magnitude, licence, capacity…), by stable name.
    pub details: BTreeMap<&'static str, Value>,
    /// Other ids of the same object that its record states, e.g. `doi:…` ([`Key`]).
    pub keys: Vec<Key>,
    /// The objects it points at (`model::Related`), in the order a client lists them.
    pub related: Vec<crate::model::Related>,
    /// How many entries of a `rel` there are when `related` holds fewer of them.
    pub related_total: BTreeMap<String, u64>,
}
impl Card {
    pub fn new(type_name: &'static str, id: String, url: String) -> Self {
        Self {
            type_name,
            id,
            url,
            name: None,
            description: None,
            image: None,
            stream: None,
            start: None,
            end: None,
            point: None,
            attribution: None,
            details: BTreeMap::new(),
            keys: vec![],
            related: vec![],
            related_total: BTreeMap::new(),
        }
    }
    /// Sets a detail, skipping nulls and empty strings and arrays.
    pub fn detail(&mut self, name: &'static str, value: impl Into<Value>) {
        let value = value.into();
        let empty = match &value {
            Value::Null => true,
            Value::String(s) => s.trim().is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        };
        if !empty {
            self.details.insert(name, value);
        }
    }
    pub fn key(&mut self, key: Key) {
        if !self.keys.contains(&key) {
            self.keys.push(key);
        }
    }

    /// The resource document of this card, from the source's new card for the link
    /// (`Context::card`). Its facts are the details as strings (lists joined with "; "), each
    /// key's value under its namespace (`doi`, `wikidata`, …) and the object's page as
    /// `page_url`; `related` and `related_total` as they are. The card's `id` is the link's root
    /// (`source_root`): when the link is another spelling, it becomes an alias of it.
    pub fn into_doc(self, mut doc: ResourceMeta, site: &str) -> ResourceMeta {
        doc.set_type(self.type_name);
        doc.site = site.into();
        doc.name = self.name;
        doc.description = self.description;
        doc.image = self.image;
        doc.stream = self.stream;
        doc.start = self.start;
        doc.end = self.end;
        if let Some(p) = self.point {
            doc.location = Some(crate::model::Point {
                lat: p.lat,
                lon: p.lon,
            });
            doc.location_source = Some(LocationSource::Page);
        }
        doc.attribution = self.attribution;
        for (name, value) in &self.details {
            if let Some(value) = fact(value) {
                doc.attributes.insert((*name).into(), value);
            }
        }
        let mut keys: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for key in &self.keys {
            if let Some((namespace, value)) = key.as_str().split_once(':') {
                keys.entry(namespace).or_default().push(value.into());
            }
        }
        for (namespace, values) in keys {
            if let Some(value) = super::list(&values) {
                doc.attributes.insert(namespace.into(), value);
            }
        }
        doc.attributes.insert("page_url".into(), self.url);
        doc.related = self.related;
        doc.related_total = self.related_total;
        doc.source_root = Some(self.id);
        doc
    }
}

/// A credit line for a record with creators and a licence: up to three creators (then "et al."),
/// a slash and the licence, e.g. "Writer, A.; Writer, B. / CC BY 4.0". Names are joined with
/// "; ", since a name may itself hold a comma ("Family, Given").
pub fn credit(creators: &[String], licence: Option<&str>) -> Option<String> {
    let names = match creators {
        [] => None,
        [a] => Some(a.clone()),
        [a, b] => Some(format!("{a}; {b}")),
        [a, b, c] => Some(format!("{a}; {b}; {c}")),
        [a, b, c, ..] => Some(format!("{a}; {b}; {c} et al.")),
    };
    match (names, licence) {
        (Some(n), Some(l)) => Some(format!("{n} / {l}")),
        (n, l) => n.or_else(|| l.map(str::to_owned)),
    }
}

/// A detail as a fact string: text as it is, numbers and booleans written out, lists joined
/// with "; ". Objects are not facts.
pub fn fact(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_owned()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Array(items) => super::list(&items.iter().filter_map(fact).collect::<Vec<_>>()),
        Value::Null | Value::Object(_) => None,
    }
}

/// The card types that happen at a time, and so carry `start` and `end`: a card with a past
/// start or end is final, so every other date is a fact. An observation is no such type: its
/// record can still be obscured, re-identified or deleted, so its time is a fact and it refreshes.
/// Every source's tests check their cards against it (`checked_doc`).
#[cfg(test)]
pub const DATED: &[&str] = &[
    "Event",
    "MedicalTrial",
    "BitcoinBlock",
    "BitcoinTransaction",
];

/// The document of a parsed card, checked the way the `official` route checks it
/// ([`checked_doc`]), and the card itself: no detail is an object, and its type is known.
#[cfg(test)]
pub fn checked(source: &dyn super::Source, card: &Card) -> ResourceMeta {
    for (name, value) in &card.details {
        assert!(
            !value.is_object(),
            "{}: detail {name} is an object",
            source.name()
        );
    }
    let doc = card
        .clone()
        .into_doc(ResourceMeta::new(&card.id, source.name(), 60), "site");
    assert_eq!(doc.type_name, card.type_name, "an unknown type");
    checked_doc(source, &doc)
}

/// A source's document, however its read built it, checked the way the `official` route checks
/// it: every attribute is one of the source's facts (or, on a card of a source that hooks pages,
/// any web attribute, `resolver::web::ATTRIBUTES`), the type is known, only a type that happens
/// at a time ([`DATED`]) or a job posting (`scheduler::next` reads its start and end apart) has
/// a start or end, and the document fits its bounds without dropping a fact or a related entry.
/// A root in the source's own scheme (`source_root`, else the link) has a page from the root
/// alone, and it and the card's page (`page_url`) are addresses of the root, unless that page
/// is one the source folds to no root (`Source::alias_root`) and names the object only in its
/// fragment, which a link keeps none of. The bounded document. Every source module's tests pass
/// the cards they parse through it, or through [`checked`].
#[cfg(test)]
pub fn checked_doc(source: &dyn super::Source, doc: &ResourceMeta) -> ResourceMeta {
    let name = source.name();
    let web = source
        .hooks_pages()
        .then_some(crate::resolver::web::ATTRIBUTES);
    for key in doc.attributes.keys() {
        assert!(
            source.facts().contains(&key.as_str())
                || web.is_some_and(|web| web.contains(&key.as_str())),
            "{name} lacks the fact {key}"
        );
    }
    let path = crate::model::type_path(&doc.type_name);
    assert!(
        path.last() == Some(&doc.type_name) && doc.type_path == path,
        "{name}: an unknown type {}",
        doc.type_name
    );
    // A past start or end makes a card final (`scheduler::next`): only things that happen at a
    // time carry them; every other date is a fact.
    if !DATED.contains(&doc.type_name.as_str()) && !crate::kinds::jobs::is_posting(doc) {
        assert!(
            doc.start.is_none() && doc.end.is_none(),
            "{name}: a {} has no start or end",
            doc.type_name
        );
    }
    let bounded = doc.clone().bounded(super::attributes()).expect("bounded");
    assert_eq!(
        bounded.attributes.len(),
        doc.attributes.len(),
        "facts dropped"
    );
    assert_eq!(bounded.related, doc.related, "related entries dropped");
    assert_eq!(
        bounded.related_total, doc.related_total,
        "related totals changed"
    );
    // A root in the source's own scheme has a page from the root alone (`Source::root_page`,
    // the identifier pages of data/spellings.json); it and the card's own page are addresses of
    // the root.
    let root = doc.source_root.as_deref().unwrap_or(&doc.url);
    if !matches!(root.split_once(':'), Some(("http" | "https", _))) {
        let page = source
            .root_page(root)
            .unwrap_or_else(|| panic!("{name}: no page for the root {root}"));
        let in_fragment = |p: &str| {
            Url::parse(p).is_ok_and(|u| u.fragment().is_some()) && source.alias_root(p).is_none()
        };
        let own_page = doc.attributes.get("page_url").filter(|p| !in_fragment(p));
        for p in std::iter::once(&page).chain(own_page) {
            assert_eq!(
                source.alias_root(p).as_deref(),
                Some(root),
                "{name}: {p} is no address of {root}"
            );
        }
    }
    bounded
}

/// The join keys of a parsed card's document (`super::own_keys`, the document `checked`), each
/// via `source`; none when it has none.
#[cfg(test)]
pub fn own_keys(source: &dyn super::Source, card: &Card) -> Vec<String> {
    match super::own_keys(&checked(source, card)) {
        Some((via, keys)) => {
            assert_eq!(via, source.name());
            keys
        }
        None => vec![],
    }
}

/// The body of a response, `None` for a status that means "no such object", or an error.
pub fn body<'a>(status: u16, body: &'a [u8], missing: &[u16]) -> Result<Option<&'a [u8]>> {
    match status {
        200 => Ok(Some(body)),
        s if missing.contains(&s) => Ok(None),
        s => bail!("unexpected status {s}"),
    }
}

/// A JSON body, `None` for a "missing" status.
pub fn json(status: u16, raw: &[u8], missing: &[u16]) -> Result<Option<Value>> {
    match body(status, raw, missing)? {
        Some(raw) => Ok(Some(serde_json::from_slice(raw)?)),
        None => Ok(None),
    }
}

/// A decimal number: one to `max_digits` ASCII digits and nothing else, read as a number, so zero
/// and leading zeros are accepted. `None` when it does not fit the type.
pub fn decimal<T: std::str::FromStr>(value: &str, max_digits: usize) -> Option<T> {
    plain(value, max_digits, |c| c.is_ascii_digit())
        .then(|| value.parse().ok())
        .flatten()
}

/// A positive decimal id: a `decimal` above zero. A caller with a further rule (no leading zero,
/// a range) keeps it as a filter.
pub fn number<T: std::str::FromStr + PartialOrd + From<u8>>(
    value: &str,
    max_digits: usize,
) -> Option<T> {
    decimal(value, max_digits).filter(|n: &T| *n > T::from(0u8))
}

/// The host of a web URL in lower case without a leading `www.`, and its non-empty path
/// segments (percent-decoding is left to the caller).
pub fn host_and_segments(uri: &str) -> Option<(String, Vec<String>)> {
    let url = web_url(uri)?;
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_owned();
    let segments = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    Some((host, segments))
}

/// An integer given as a number or as a decimal string.
pub fn int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}
/// A number given as a number or as a decimal string.
pub fn float(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|f: &f64| f.is_finite())
}
/// Plain text of an HTML fragment: tags dropped, entities decoded, scripts and styles skipped,
/// one line per block (`p`, `div`, `li`, `br`, `jats:p`, …), inline tags splitting no word,
/// white space collapsed, a text's own line breaks kept inside `<pre>` and in text without
/// blocks (`html::text_lines`, the one reading). `None` when nothing is left.
pub fn html_text(html: &str) -> Option<String> {
    crate::resolver::html::text_lines(html)
}

/// The time `seconds` after the Unix epoch; `None` for one out of the calendar's range.
pub fn unix_seconds(seconds: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_opt(seconds, 0).single()
}
/// A time from Unix seconds.
pub fn unix(v: &Value) -> Option<DateTime<Utc>> {
    unix_seconds(int(v)?)
}
/// A time from Unix milliseconds.
pub fn unix_ms(v: &Value) -> Option<DateTime<Utc>> {
    Utc.timestamp_millis_opt(int(v)?).single()
}
/// A date given as `YYYY-MM-DD`, in that form. The parser also reads `2020-1-1` and
/// `+2020-01-01`: the date kept is the parsed one written out, so each day has one spelling
/// (and a link that names a day one root).
pub fn iso_date(value: &str) -> Option<String> {
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    Some(date.format("%Y-%m-%d").to_string())
}
/// A date given as `YYYYMMDD`, as `YYYY-MM-DD` (`20260106` as `2026-01-06`).
pub fn compact_date(value: &str) -> Option<String> {
    let date = NaiveDate::parse_from_str(value, "%Y%m%d").ok()?;
    Some(date.format("%Y-%m-%d").to_string())
}
/// A time from RFC 3339, or from a date (`YYYY-MM-DD`, read as midnight UTC).
pub fn time(v: &Value) -> Option<DateTime<Utc>> {
    let s = v.as_str()?.trim();
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()
                .map(|d| d.and_hms_opt(0, 0, 0).expect("midnight").and_utc())
        })
}

/// The Q-id of a Wikidata entity URL (`https://www.wikidata.org/wiki/Q…`), and nothing else.
pub fn wikidata_id(v: &Value) -> Option<String> {
    let (host, segments) = host_and_segments(v.as_str()?)?;
    let [kind, q] = segments.as_slice() else {
        return None;
    };
    let digits = q.strip_prefix('Q')?;
    (host == "wikidata.org"
        && matches!(kind.as_str(), "wiki" | "entity")
        && plain(digits, 12, |c| c.is_ascii_digit())
        && !digits.starts_with('0'))
    .then(|| q.clone())
}
/// First path segments that are a GitLab instance's own pages, never a namespace: whoever reads
/// GitLab project links (the GitLab source, the package lookups) skips them.
pub const GITLAB_RESERVED: &[&str] = &[
    "-",
    ".well-known",
    "abuse_reports",
    "admin",
    "api",
    "assets",
    "dashboard",
    "explore",
    "groups",
    "help",
    "import",
    "jwt",
    "oauth",
    "profile",
    "projects",
    "public",
    "s",
    "search",
    "sitemap",
    "snippets",
    "uploads",
    "users",
    "v2",
];
/// First path segments that are GitHub's own pages, never an owner: whoever reads github.com
/// repository links (the GitHub source, the package lookups) skips them.
pub const GITHUB_RESERVED: &[&str] = &[
    "about",
    "account",
    "advisories",
    "apps",
    "codespaces",
    "collections",
    "contact",
    "copilot",
    "customer-stories",
    "dashboard",
    "discussions",
    "enterprise",
    "events",
    "explore",
    "features",
    "issues",
    "join",
    "login",
    "logout",
    "marketplace",
    "mobile",
    "new",
    "notifications",
    "organizations",
    "orgs",
    "pricing",
    "pulls",
    "readme",
    "resources",
    "search",
    "security",
    "sessions",
    "settings",
    "signup",
    "site",
    "solutions",
    "sponsors",
    "stars",
    "team",
    "topics",
    "trending",
    "users",
    "watching",
];
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wikidata_ids() {
        let q = |s: &str| wikidata_id(&serde_json::json!(s));
        assert_eq!(
            q("https://www.wikidata.org/wiki/Q18689458").as_deref(),
            Some("Q18689458")
        );
        assert_eq!(
            q("http://www.wikidata.org/entity/Q5582").as_deref(),
            Some("Q5582")
        );
        for bad in [
            "",
            "https://www.wikidata.org/wiki/P31",
            "https://www.wikidata.org/wiki/Q",
            "https://www.wikidata.org/wiki/Q01",
            "https://www.wikidata.org/wiki/Q1/x",
            "https://example.org/wiki/Q5582",
        ] {
            assert_eq!(q(bad), None, "{bad}");
        }
    }

    use serde_json::json;

    #[test]
    fn numbers() {
        assert_eq!(number::<u64>("42", 12), Some(42));
        assert_eq!(number::<u64>("007", 12), Some(7));
        assert_eq!(number::<u64>("123456789012", 12), Some(123_456_789_012));
        assert_eq!(number::<u16>("50", 2), Some(50));
        assert_eq!(number::<u32>("4294967296", 10), None);
        assert_eq!(number::<u64>("99999999999999999999", 20), None);
        for bad in [
            "",
            "0",
            "000",
            "1234567890123",
            "-1",
            "+1",
            "1.0",
            " 1",
            "1 ",
            "１",
            "x",
        ] {
            assert_eq!(number::<u64>(bad, 12), None, "{bad:?}");
        }
        assert_eq!(decimal::<u64>("0", 8), Some(0));
        assert_eq!(decimal::<u64>("000", 8), Some(0));
        assert_eq!(decimal::<u64>("0042", 8), Some(42));
        assert_eq!(decimal::<u16>("0000", 4), Some(0));
        for bad in ["", "123456789", "-1", "+1", "1x", "１"] {
            assert_eq!(decimal::<u64>(bad, 8), None, "{bad:?}");
        }
    }

    /// `iso_date` on the dates the eCFR links (`/on/{date}/`) and legislation.gov.uk's points in
    /// time were read with before the two sources shared it.
    #[test]
    fn a_dashed_date_is_written_one_way() {
        for (given, kept) in [
            ("2020-01-01", Some("2020-01-01")),
            ("2020-1-1", Some("2020-01-01")),
            ("2020-01-1", Some("2020-01-01")),
            ("+2020-01-01", Some("2020-01-01")),
            ("2020-1-31", Some("2020-01-31")),
            ("+2020-01-31", Some("2020-01-31")),
            ("2024-02-29", Some("2024-02-29")),
            ("1999-12-31", Some("1999-12-31")),
            ("2023-02-29", None),
            ("2020-13-01", None),
            ("2020-00-10", None),
            ("2020-01-32", None),
            ("2020-01", None),
            ("20200101", None),
            ("2020-01-01T00:00:00", None),
            ("2020-01-01/", None),
            ("yesterday", None),
            ("enacted", None),
            ("", None),
        ] {
            assert_eq!(iso_date(given).as_deref(), kept, "{given:?}");
        }
    }

    /// `compact_date` on the dates SEC filing headers (`FILING-DATE`, `PERIOD`) and Fedlex
    /// versions were read with before the two sources shared it.
    #[test]
    fn a_compact_date_is_written_with_dashes() {
        for (given, kept) in [
            ("20260106", Some("2026-01-06")),
            ("20260101", Some("2026-01-01")),
            ("20240303", Some("2024-03-03")),
            ("20240229", Some("2024-02-29")),
            ("19991231", Some("1999-12-31")),
            // A day of one digit is read too (Fedlex's `version_date` writes it out in full).
            ("2024033", Some("2024-03-03")),
            ("20230229", None),
            ("20241303", None),
            ("20240001", None),
            ("20240132", None),
            ("202403031", None),
            ("2024-03-03", None),
            ("2024", None),
            ("de", None),
            ("", None),
        ] {
            assert_eq!(compact_date(given).as_deref(), kept, "{given:?}");
        }
    }

    /// `unix_seconds` on the times Hacker News, Stack Exchange, Reddit and Podcast Index gave
    /// when each converted them itself, and at the calendar's ends.
    #[test]
    fn unix_seconds_are_a_time() {
        for (seconds, time) in [
            (1175714200, Some("2007-04-04T19:16:40+00:00")),
            (1340805096, Some("2012-06-27T13:51:36+00:00")),
            (1776700800, Some("2026-04-20T16:00:00+00:00")),
            (1600000000, Some("2020-09-13T12:26:40+00:00")),
            (1503539857, Some("2017-08-24T01:57:37+00:00")),
            (0, Some("1970-01-01T00:00:00+00:00")),
            (-1, Some("1969-12-31T23:59:59+00:00")),
            (i64::MAX, None),
            (i64::MIN, None),
        ] {
            assert_eq!(
                unix_seconds(seconds).map(|t| t.to_rfc3339()).as_deref(),
                time,
                "{seconds}"
            );
        }
        // `unix` reads the same seconds from a number or a decimal string.
        for v in [
            json!(1503539857),
            json!("1503539857"),
            json!(" 1503539857 "),
        ] {
            assert_eq!(unix(&v), unix_seconds(1503539857), "{v}");
        }
        for v in [
            json!(1.5),
            json!("1.5"),
            json!(null),
            json!(true),
            json!("x"),
        ] {
            assert_eq!(unix(&v), None, "{v}");
        }
    }

    #[test]
    fn statuses() {
        assert_eq!(body(200, b"x", &[404]).unwrap(), Some(&b"x"[..]));
        assert_eq!(body(404, b"x", &[404]).unwrap(), None);
        assert!(body(429, b"x", &[404]).is_err());
        assert!(body(500, b"x", &[404]).is_err());
        assert!(json(200, b"{", &[404]).is_err());
    }

    #[test]
    fn values() {
        assert_eq!(int(&json!("36108321892")), Some(36108321892));
        assert_eq!(int(&json!(7)), Some(7));
        assert_eq!(float(&json!("1.5")), Some(1.5));
        assert_eq!(text(&json!("  ")), None);
        assert_eq!(
            unix(&json!(1503539857)).unwrap().to_rfc3339(),
            "2017-08-24T01:57:37+00:00"
        );
        assert_eq!(
            time(&json!("2023-10-13T09:32:44.000Z"))
                .unwrap()
                .to_rfc3339(),
            "2023-10-13T09:32:44+00:00"
        );
        assert_eq!(
            time(&json!("2020-04-30")).unwrap().to_rfc3339(),
            "2020-04-30T00:00:00+00:00"
        );
        assert_eq!(Point::new(0.0, 0.0), None);
        assert_eq!(Point::new(91.0, 0.0), None);
    }

    #[test]
    fn credits() {
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(credit(&[], None), None);
        assert_eq!(credit(&[], Some("CC0 1.0")).as_deref(), Some("CC0 1.0"));
        assert_eq!(credit(&names(&["A"]), None).as_deref(), Some("A"));
        assert_eq!(
            credit(&names(&["Writer, A.", "Writer, B."]), Some("CC BY 4.0")).as_deref(),
            Some("Writer, A.; Writer, B. / CC BY 4.0")
        );
        assert_eq!(
            credit(&names(&["A", "B", "C", "D"]), Some("CC BY 4.0")).as_deref(),
            Some("A; B; C et al. / CC BY 4.0")
        );
    }

    #[test]
    fn card_skips_empty_details() {
        let mut card = Card::new("Thing", "x:1".into(), "https://a/1".into());
        card.detail("empty", "");
        card.detail("none", Value::Null);
        card.detail("n", 3);
        assert_eq!(card.details.keys().collect::<Vec<_>>(), [&"n"]);
    }

    #[test]
    fn html_to_text() {
        assert_eq!(
            html_text("<p>A&nbsp;<em>B</em> &amp; C</p><p>D<br>E</p><script>x</script>").as_deref(),
            Some("A B & C\nD\nE")
        );
        assert_eq!(html_text(" <span> </span> "), None);
        assert_eq!(html_text("plain"), Some("plain".into()));
    }

    #[test]
    fn urls() {
        assert_eq!(encode("a/b c"), "a%2Fb%20c");
        let (host, segments) = host_and_segments("https://WWW.Example.org/a//b/").unwrap();
        assert_eq!(
            (host.as_str(), segments),
            ("example.org", vec!["a".into(), "b".into()])
        );
        assert!(host_and_segments("ftp://example.org/a").is_none());
        // A port, a user name or a password is never a service's own link form.
        for uri in [
            "https://example.org:8443/a",
            "https://user@example.org/a",
            "https://user:secret@example.org/a",
        ] {
            assert!(host_and_segments(uri).is_none(), "{uri}");
        }
        assert!(host_and_segments("https://example.org:443/a").is_some());
    }

    #[test]
    fn image_urls() {
        assert_eq!(
            image_url("https://images.example.org/a/web.jpg?v=1").as_deref(),
            Some("https://images.example.org/a/web.jpg?v=1")
        );
        assert_eq!(
            image_url("https://images.example.org/a b.jpg").as_deref(),
            Some("https://images.example.org/a%20b.jpg")
        );
        for bad in [
            "",
            "http://images.example.org/a.jpg",
            "data:image/png;base64,iVBORw0KGgo=",
            "javascript:alert(1)",
            "ftp://images.example.org/a.jpg",
            "//images.example.org/a.jpg",
            "/a.jpg",
            "a.jpg",
            "https://images.example.org:8443/a.jpg",
            "https://user@images.example.org/a.jpg",
            "https://user:secret@images.example.org/a.jpg",
        ] {
            assert_eq!(image_url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn web_addresses() {
        use serde_json::json;
        for good in [
            "https://example.org/a?b=1",
            "http://example.org",
            "http://example.org:8000/feed.xml",
        ] {
            assert_eq!(web_address(&json!(good)).as_deref(), Some(good));
        }
        for bad in [
            json!("javascript:void(0)"),
            json!("data:text/html,a"),
            json!("file:///srv/a"),
            json!("example.org"),
            json!("/a"),
            json!(""),
            json!(null),
            json!(7),
        ] {
            assert_eq!(web_address(&bad), None, "{bad}");
        }
    }

    #[test]
    fn image_licences() {
        use ImageLicence::{By, ByWithTerms, Cc0, PublicDomainMark};
        for (name, licence) in [
            ("cc0", Cc0),
            ("CC0", Cc0),
            ("CC0 1.0", Cc0),
            ("cc0-1.0", Cc0),
            ("cc-zero", Cc0),
            ("Public Domain Mark 1.0", PublicDomainMark),
            ("cc-by", By),
            ("cc-by-4.0", By),
            ("cc-by-3.0-us", By),
            ("CC BY 4.0", By),
            ("CC BY 2.5", By),
            ("cc-by-nc", ByWithTerms),
            ("cc-by-sa", ByWithTerms),
            ("cc-by-nd", ByWithTerms),
            ("cc-by-nc-sa", ByWithTerms),
            ("cc-by-nc-nd-4.0", ByWithTerms),
            ("CC BY-NC 4.0", ByWithTerms),
            ("CC BY-SA 4.0", ByWithTerms),
            ("CC BY-NC-SA 3.0", ByWithTerms),
        ] {
            assert_eq!(image_licence(name), Some(licence), "{name}");
        }
        for other in [
            "",
            "cc",
            "cc-",
            "cc-by-",
            "cc-by-x",
            "CC BY + CC0",
            "CC SA 1.0",
            "cc0x",
            "CC0 Universal",
            "pd",
            "gfdl",
            "Public Domain",
            "mit",
            "MIT",
            "In Copyright",
            "all rights reserved",
            "by",
        ] {
            assert_eq!(image_licence(other), None, "{other:?}");
        }
    }
}
