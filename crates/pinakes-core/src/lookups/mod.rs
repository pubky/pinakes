//! Exact lookups on external services, as pure request builders and response parsers, and the
//! "also on" sources that run them ([`Family::sources`]).
//!
//! A builder returns the `Request` to send; a source fetches
//! it through Egress and hands the status and body to the matching parser. Parsers return
//! `Ok(None)` (or an empty result) when the service answers that the object does not exist, and
//! an error for anything else they cannot read, so the caller retries later.
//!
//! Every join is exact: a key read from the service that owns it, compared byte for byte (after
//! the key's own normalisation). No title or name matching.
pub(crate) use crate::forms::digits;
use crate::forms::{encode, encode_path, plain, present};
use anyhow::{bail, Result};
use std::fmt;
use url::Url;

pub mod apps;
pub mod archive;
pub mod games;
pub mod packages;
pub mod papers;
pub mod places;
pub mod wikidata;

/// A lookup family: the pure parsers of one kind of service (`lookups/<family>.rs`) and the also-on
/// sources that run them (its `also_on` module). Listed once in [`FAMILIES`].
pub trait Family: Send + Sync {
    /// Its module, its page in docs/sources and its fixture directory.
    #[cfg(any(test, feature = "test-util"))]
    fn name(&self) -> &'static str;
    /// Its also-on sources, in the order they run (after the other also-on sources).
    fn sources(&self) -> Vec<std::sync::Arc<dyn crate::also_on::Source>>;
}
/// Every lookup family, one line each, in the order their sources run.
pub static FAMILIES: &[&dyn Family] = &[
    &places::Lookups,
    &papers::Lookups,
    &packages::Lookups,
    &games::Lookups,
    &apps::Lookups,
    &archive::Lookups,
];

/// One HTTP GET to an external API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub url: Url,
    /// The `Accept` header, when the API needs a specific one.
    pub accept: Option<&'static str>,
    /// Whether the request follows redirects; `false` answers the redirect itself (its status
    /// and `location`), where the redirect target is the answer.
    pub follow_redirects: bool,
}
impl Request {
    fn get(url: &str) -> Option<Self> {
        Some(Self {
            url: Url::parse(url).ok()?,
            accept: None,
            follow_redirects: true,
        })
    }
}

/// A link to the same object on another service, derived from an exact lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// The service's name as shown to people, e.g. "Software Heritage".
    pub site: String,
    pub uri: String,
    /// The source the link was derived from, e.g. `wikidata` or `unpaywall`.
    pub via: &'static str,
    /// What the link is, when the service offers more than one kind, e.g. `pdf`.
    pub kind: Option<&'static str>,
    /// When the linked copy was made (RFC 3339), for archived copies.
    pub at: Option<String>,
}
impl Link {
    fn new(site: impl Into<String>, uri: impl Into<String>, via: &'static str) -> Self {
        Self {
            site: site.into(),
            uri: uri.into(),
            via,
            kind: None,
            at: None,
        }
    }
    fn kind(mut self, kind: &'static str) -> Self {
        self.kind = Some(kind);
        self
    }
}

/// An exact join key, `{namespace}:{value}`, e.g. `wikidata:Q7024` or `osm:relation/2888417`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(String);
impl Key {
    fn new(namespace: &str, value: &str) -> Self {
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

/// What one lookup found: the keys it proved and the links it derived.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub keys: Vec<Key>,
    pub links: Vec<Link>,
}
impl Found {
    fn push_key(&mut self, key: Key) {
        if !self.keys.contains(&key) {
            self.keys.push(key);
        }
    }
    fn push_link(&mut self, link: Link) {
        if !self.links.iter().any(|l| l.uri == link.uri) {
            self.links.push(link);
        }
    }
}

/// The plain name of a service the also-on sources read or link to, by its link: the name their
/// derived links carry ("OpenStreetMap", "Google Play", "crates.io", "DOI"), so a tagged member
/// of a group and a derived link to the same service read as one service. Only an object's own
/// page is named (a game, an app, a package, a repository, a paper, a place: the forms its source
/// recognizes); any other page on those hosts (a topic list, a search, a user's page, a page
/// under an object) is `None`, so it takes no service's place on a card. OpenStreetMap, Wikidata
/// and DOI are named here; every other service by the source that reads it
/// (`also_on::Source::service_name`).
pub fn service_name(uri: &str) -> Option<&'static str> {
    if uri.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("doi:")) {
        return crate::links::doi(uri).map(|_| "DOI");
    }
    let url = web_url(uri)?;
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    match host {
        "openstreetmap.org" | "osm.org" => {
            return crate::links::osm::parse_id(uri).map(|_| "OpenStreetMap")
        }
        "wikidata.org" | "m.wikidata.org" => {
            return wikidata::wikidata_item(uri).map(|_| "Wikidata")
        }
        "doi.org" | "dx.doi.org" => return crate::links::doi(uri).map(|_| "DOI"),
        _ => {}
    }
    crate::also_on::registered()
        .iter()
        .find_map(|s| s.service_name(host, &url))
}

/// The site a card names, the first of:
/// 1. the app path segment of a `pubky://` object;
/// 2. the service a link is on when its URL alone says (a music service, a Wikipedia edition,
///    MusicBrainz, Wikidata, a service the lookups know), so a card not read yet never shows a
///    raw host for it;
/// 3. the name of the source that reads the link or its host ([`source_site`]), whatever its
///    read stored;
/// 4. the name the read gave (`doc_site`: the page's `og:site_name`, its JSON-LD site name or
///    `application-name`, or what its source stored), as [`site_name`] cleans it, unless it only
///    spells the host;
/// 5. the name the also-on sources' own links give the service ([`link_site`]: `Netflix`,
///    `Letterboxd`), for a page that names no site;
/// 6. the host without a leading `www.`.
///
/// Computed when the card is served, so it is the same on every stored card at once.
pub fn site(uri: &str, doc_site: Option<&str>, host: Option<&str>) -> Option<String> {
    if let Some(path) = uri.strip_prefix("pubky://") {
        let mut parts = path.split('/').skip(1);
        if parts.next() == Some("pub") {
            if let Some(app) = present(parts.next()) {
                return Some(app);
            }
        }
    }
    let url_host = web_url(uri).and_then(|u| u.host_str().map(str::to_owned));
    let host = present(host).or(url_host);
    service_site(uri)
        .or_else(|| source_site(uri).map(Into::into))
        .or_else(|| doc_site.and_then(|s| site_name(s, host.as_deref())))
        .or_else(|| link_site(uri).map(Into::into))
        .or_else(|| host.as_deref().and_then(bare_host))
}
/// The one name `facet=host` gives a host (`HostFacet::site`), from a few of its links in a
/// fixed order (`uris`) and the name its documents give most often (`doc_site`, the most
/// frequent first, ties by text), by the order [`site`] follows for a card: the service its
/// links are on, the source that reads the host or its links, that name, the also-on sources'
/// name, the host without `www.`. The same set always gives the same name.
pub fn host_site(host: &str, uris: &[&str], doc_site: Option<&str>) -> String {
    uris.iter()
        .find_map(|u| service_site(u))
        .or_else(|| host_source_site(host).map(Into::into))
        .or_else(|| uris.iter().find_map(|u| source_site(u)).map(Into::into))
        .or_else(|| doc_site.and_then(|s| site_name(s, Some(host))))
        .or_else(|| uris.iter().find_map(|u| link_site(u)).map(Into::into))
        .or_else(|| bare_host(host))
        .unwrap_or_else(|| host.to_owned())
}
/// The most characters a site name keeps ([`site_name`]): a page's `og:site_name` is sometimes
/// a whole tagline.
pub const SITE_NAME_CAP: usize = 64;
/// A site name as a card shows it: control and invisible characters (zero-width characters,
/// bidirectional marks, soft hyphens, byte order marks) dropped, each run of white space one
/// space, trimmed and cut to [`SITE_NAME_CAP`] characters. `None` when nothing is left, or when
/// the name only spells the link's host as hosts are written (`www.example.org`, `example.org`):
/// a host is no name, but a brand in its own letter case is (`Crypto.com`).
pub fn site_name(raw: &str, host: Option<&str>) -> Option<String> {
    let mut name = String::new();
    let mut space = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            space = !name.is_empty();
        } else if !invisible(c) {
            if space {
                name.push(' ');
                space = false;
            }
            name.push(c);
        }
    }
    let mut name: String = name.chars().take(SITE_NAME_CAP).collect();
    name.truncate(name.trim_end().len());
    if name.is_empty() {
        return None;
    }
    // The host as the host itself is written (lower case, with or without `www.`): a name a
    // page writes in its own case (`Crypto.com`, `Mastodon.social`) is the site's brand.
    let spells = |h: &str| {
        let h = h.trim_end_matches('.').to_ascii_lowercase();
        name == h || h.strip_prefix("www.").is_some_and(|b| name == b)
    };
    (!host.is_some_and(spells)).then_some(name)
}
/// A character that shows nothing of its own: a control or format character (zero-width,
/// bidirectional, soft hyphen, byte order mark, tag), a variation selector, a Hangul filler, or a
/// private-use one (an icon font's glyph, empty without that font).
fn invisible(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
            | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFB}' | '\u{E0000}'..='\u{E0FFF}'
            | '\u{E000}'..='\u{F8FF}' | '\u{F0000}'..='\u{10FFFF}')
}
/// A host without a leading `www.` (`www.netflix.com` → `netflix.com`), as a card names a site
/// nothing else names.
fn bare_host(host: &str) -> Option<String> {
    let host = host.trim_end_matches('.');
    let bare = match host.get(..4) {
        Some(p) if p.eq_ignore_ascii_case("www.") && host.len() > 4 => &host[4..],
        _ => host,
    };
    present(Some(bare))
}
/// The name of the source that reads `uri`, when it names its service: an official source's
/// ([`crate::sources::Source::site`]: `X`, `EUR-Lex`) or an event platform's
/// ([`crate::event::adapters::Definition::site`]: `Google Calendar`). A source of many sites
/// (a forum software, a forge) names none.
pub fn source_site(uri: &str) -> Option<&'static str> {
    web_url(uri)
        .and_then(|u| u.host_str().and_then(host_source_site))
        .or_else(|| crate::sources::reading(uri).and_then(|s| s.site(uri)))
        .or_else(|| crate::event::adapters::detect(uri).and_then(|d| d.site.as_deref()))
}
/// The name of the source that reads links on `host`, whatever the page: an official source
/// whose own example links are on that host and name it, unless it is a service under one path
/// of that host (`x.com` → `X`, `gitlab.com` → `GitLab`; not `www.google.com`), or an event platform on one of its domains or their subdomains
/// (`calendar.google.com` → `Google Calendar`, also for a calendar's embed page). `www.` and
/// case aside. A host two sources name differently is named by neither.
pub fn host_source_site(host: &str) -> Option<&'static str> {
    static BY_HOST: std::sync::OnceLock<std::collections::HashMap<String, Option<&'static str>>> =
        std::sync::OnceLock::new();
    let bare = |h: &str| {
        let h = h.trim_end_matches('.').to_ascii_lowercase();
        h.strip_prefix("www.").map(str::to_owned).unwrap_or(h)
    };
    let by_host = BY_HOST.get_or_init(|| {
        let mut map = std::collections::HashMap::new();
        for source in crate::sources::REGISTRY
            .iter()
            .filter(|s| s.site_is_the_host())
        {
            for example in source.examples().iter().filter(|e| source.reads(e.uri)) {
                let (Some(name), Some(url)) = (source.site(example.uri), web_url(example.uri))
                else {
                    continue;
                };
                let Some(h) = url.host_str() else { continue };
                map.entry(bare(h))
                    .and_modify(|n: &mut Option<&'static str>| {
                        if *n != Some(name) {
                            *n = None;
                        }
                    })
                    .or_insert(Some(name));
            }
        }
        map
    });
    let host = bare(host);
    if let Some(name) = by_host.get(&host) {
        return *name;
    }
    crate::event::adapters::definitions().iter().find_map(|d| {
        let name = d.site.as_deref()?;
        d.domains
            .iter()
            .any(|dom| {
                let dom = bare(dom);
                host == dom
                    || host
                        .strip_suffix(dom.as_str())
                        .is_some_and(|p| p.ends_with('.'))
            })
            .then_some(name)
    })
}
/// The name the also-on sources' own links give the service a link is on
/// (`also_on::Source::link_site`: a Netflix or Letterboxd title, a Pocket Casts show).
pub fn link_site(uri: &str) -> Option<&'static str> {
    crate::also_on::registered()
        .iter()
        .find_map(|s| s.link_site(uri))
}
/// The service a link is on, by its URL alone.
pub(crate) fn service_site(uri: &str) -> Option<String> {
    if let Some(link) = crate::music::parse(uri) {
        return Some(link.service.name().to_owned());
    }
    if let Some(article) = crate::wikipedia::parse(uri) {
        return Some(format!("Wikipedia ({})", article.lang));
    }
    if crate::links::musicbrainz::entity_link(uri).is_some()
        || crate::links::musicbrainz::isrc_link(uri).is_some()
    {
        return Some("MusicBrainz".into());
    }
    if crate::links::wikidata::item_link(uri).is_some() {
        return Some("Wikidata".into());
    }
    service_name(uri).map(Into::into)
}

/// The join key a search names (`key={namespace}:{value}`), normalized as the sources record
/// it, or `None` when no source records that namespace: an OSM object and a DOI here, every
/// other namespace by the source that records it (`also_on::Source::search_key`).
pub fn search_key(namespace: &str, value: &str) -> Option<String> {
    let key = match namespace {
        "osm" => {
            let (kind, id) = value.split_once('/')?;
            (matches!(kind, "node" | "way" | "relation") && digits(id))
                .then(|| Key::new("osm", value))?
        }
        "doi" => Key::new("doi", &crate::links::doi(&format!("doi:{value}"))?),
        _ => {
            return crate::also_on::registered()
                .iter()
                .find_map(|s| s.search_key(namespace, value))
        }
    };
    Some(key.0)
}

/// The body of a response, `None` for a status that means "no such object", or an error.
fn body<'a>(status: u16, body: &'a [u8], missing: &[u16]) -> Result<Option<&'a [u8]>> {
    match status {
        200 => Ok(Some(body)),
        s if missing.contains(&s) => Ok(None),
        s => bail!("unexpected status {s}"),
    }
}

/// Whether a link's query only picks a tab or marks where the link was shared from (`tab`,
/// `ref`, `utm_*`, …), so that the page is the one its path names.
pub(crate) fn harmless_query(url: &Url) -> bool {
    url.query_pairs().all(|(k, _)| {
        matches!(
            &*k,
            "tab" | "ref" | "ref_src" | "ref_type" | "source" | "fbclid" | "gclid"
        ) || k.starts_with("utm_")
    })
}

/// An `https` or `http` URL with a host, as given (no rewriting).
fn web_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "https" | "http") && url.host_str().is_some()).then_some(url)
}

// What the also-on sources running these lookups share.
use crate::{
    also_on::{self, Context},
    hubs,
    resolver::{egress::FetchOptions, RetryLater},
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;

impl Found {
    /// As the also-on machinery records it: every key vouched for by `via`.
    pub fn into_also_on(self, via: &str) -> also_on::Found {
        also_on::Found {
            keys: self
                .keys
                .into_iter()
                .map(|k| also_on::Key {
                    key: k.0,
                    via: via.into(),
                })
                .collect(),
            links: self
                .links
                .into_iter()
                .map(|l| {
                    let mut link = also_on::Link::new(l.uri, l.site, l.via);
                    link.kind = l.kind.map(str::to_owned);
                    link.at = l.at.and_then(|at| at.parse().ok());
                    link
                })
                .collect(),
            ..Default::default()
        }
    }
}

/// A JSON GET through the shared discovery cache (an hour). A busy service (408, 429, 5xx) answers
/// `RetryLater` with `class` (`resolver::busy`); every other status is the caller's. A Wikidata read takes the
/// hubs' larger cap (a much-edited item), as the hubs' own reads of the same URL do.
pub(crate) async fn get(cx: &Context, url: &str, class: &'static str) -> Result<(u16, Vec<u8>)> {
    let options = FetchOptions {
        accept: Some("application/json".into()),
        body_cap: url
            .starts_with("https://www.wikidata.org/")
            .then(|| hubs::body_cap(&cx.egress)),
        ..Default::default()
    };
    let f = cx
        .egress
        .discover(url, &options, cx.egress.config().discovery_secs)
        .await?;
    crate::resolver::busy(&f, class)?;
    Ok((f.status, f.body))
}

/// One Wikidata item, as the raw entity (for every claim type, URLs included) and as the hub
/// reads it (external IDs and sitelinks), or `None` when it has none, Wikidata does not know the
/// ID, or its answer is over the cap. The request is the hub's own and is read as the hub reads
/// it, so both share its cache: a busy Wikidata, one that says so with 200 too (`maxlag`,
/// `ratelimited`), is a retry and no answer the cache keeps.
pub(crate) async fn item(cx: &Context, qid: &str) -> Result<Option<(Value, hubs::wikidata::Item)>> {
    // An item over its read's cap is no answer: asking again would read the same megabytes.
    let answer = match hubs::wikidata::entities_answer(&cx.egress, &[qid.to_owned()]).await {
        Err(error) if crate::resolver::egress::over_cap(&error) => return Ok(None),
        answer => answer?,
    };
    let Some(answer) = answer else {
        return Ok(None);
    };
    if let Some(error) = answer.get("error") {
        if error["code"] == "no-such-entity" {
            return Ok(None);
        }
        bail!("wikidata error: {}", error["code"]);
    }
    Ok(items(answer)?.remove(qid))
}
/// The items of a `wbgetentities` answer by their own ID, each as the raw entity and as the hub
/// reads it.
pub(crate) fn items(answer: Value) -> Result<BTreeMap<String, (Value, hubs::wikidata::Item)>> {
    // One parse of the body (up to the hubs' cap) for both readings.
    let hub = hubs::wikidata::parse_entities(&answer);
    let mut raw = wikidata::entities(answer)?;
    Ok(hub
        .into_iter()
        .filter_map(|item| Some((item.qid.clone(), (raw.remove(&item.qid)?, item))))
        .collect())
}

/// A request a builder made, through the shared discovery cache (an hour), with its `Accept`.
/// A busy service (408, 429, 5xx) answers `RetryLater` with `class` (`resolver::busy`).
pub(crate) async fn send(
    cx: &Context,
    request: &Request,
    class: &'static str,
) -> Result<crate::resolver::egress::Fetched> {
    let options = FetchOptions {
        accept: Some(request.accept.unwrap_or("application/json").into()),
        // JSON under its own media types: PyPI's provenance, JSON:API.
        extra_types: &[
            "application/vnd.pypi.integrity.v1+json",
            "application/vnd.api+json",
        ],
        keep_redirect: !request.follow_redirects,
        ..Default::default()
    };
    let f = cx
        .egress
        .discover(
            request.url.as_str(),
            &options,
            cx.egress.config().discovery_secs,
        )
        .await?;
    // A 429 gets here as an answer only from a page kept for its in-page redirect
    // (`keep_redirect`), fresh or from the discovery cache: a wait, as any other busy answer.
    crate::resolver::busy(&f, class)?;
    Ok(f)
}

/// A secondary service's answer, or nothing when its request failed: the lookup goes on with
/// what the link and the other services gave, the failure is counted
/// (`pinakes_also_on_service_errors_total{service,class}`), and `retry` is set, so the worker
/// brings the run back after its backoff (or the wait the service named, when longer) instead
/// of after the source's lifetime.
pub(crate) fn secondary<T>(
    service: &'static str,
    retry: &mut Option<Duration>,
    result: Result<T>,
) -> Option<T> {
    match result {
        Ok(answer) => Some(answer),
        Err(error) => {
            let class = crate::resolver::error_class(&error);
            crate::telemetry::also_on_service_error(service, class);
            tracing::debug!(
                service,
                class,
                "secondary service failed; the lookup goes on without it"
            );
            let asked = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<RetryLater>())
                .map_or(Duration::ZERO, |r| Duration::from_secs(r.seconds));
            *retry = Some(retry.map_or(asked, |r| r.max(asked)));
            None
        }
    }
}

/// `found` as recorded, with `retry` set when a secondary service failed; then none of the rows
/// the source recorded before is deleted until the run comes back (`also_on::Keep::All`): the
/// failed service's part is not in this answer.
pub(crate) fn with_retry(mut found: also_on::Found, retry: Option<Duration>) -> also_on::Found {
    if retry.is_some() {
        found.keep_stored = also_on::Keep::All;
    }
    found.retry_after = retry;
    found
}

#[cfg(test)]
pub(crate) mod fixture {
    //! Recorded responses: `tests/fixtures/lookups/<family>/` (each family's, gone with it) and
    //! `tests/fixtures/lookups/shared/` (Wikidata items several families read); see each
    //! directory's `provenance.json`.
    use crate::{
        also_on::{self, Context, Subject},
        model::ResourceMeta,
    };
    use serde_json::Value;
    use std::io::Read;

    const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/lookups");
    /// The fixture directories this build has.
    fn dirs() -> Vec<std::path::PathBuf> {
        let mut dirs: Vec<_> = std::fs::read_dir(DIR)
            .expect("fixtures")
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        dirs
    }

    /// A recorded response, from whichever directory holds it.
    pub fn read(name: &str) -> Vec<u8> {
        let path = dirs()
            .into_iter()
            .map(|d| d.join(name))
            .find(|p| p.exists())
            .unwrap_or_else(|| panic!("no fixture {name}"));
        let raw = std::fs::read(path).expect("fixture");
        if name.ends_with(".gz") {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(raw.as_slice())
                .read_to_end(&mut out)
                .expect("gzip fixture");
            out
        } else {
            raw
        }
    }
    pub const JSON: &str = "application/json";

    /// `link` with a multibyte character inserted at every boundary, for checks that may never
    /// slice a string inside one.
    pub fn multibyte_spellings(links: &[&str]) -> Vec<String> {
        let mut out = vec![];
        for link in links {
            for at in (0..=link.len()).filter(|i| link.is_char_boundary(*i)) {
                for insert in ["é", "€", "😀", "\u{301}"] {
                    out.push(format!("{}{insert}{}", &link[..at], &link[at..]));
                }
            }
        }
        out
    }
    /// Answers no parser expects (JSON of the wrong shape, other types, no JSON), with the
    /// statuses they may come with.
    pub fn malformed_answers() -> Vec<(u16, &'static [u8])> {
        let raws: [&'static [u8]; 9] = [
            b"[]",
            b"false",
            b"null",
            b"1",
            b"\"x\"",
            b"{}",
            b"{\"data\": 1, \"message\": [], \"entities\": false, \"records\": {}}",
            b"[{}]",
            b"not json",
        ];
        raws.iter()
            .flat_map(|raw| [(200, *raw), (404, *raw)])
            .collect()
    }

    pub fn subject(uri: &str, wikidata: Option<&str>) -> Subject {
        let mut doc = ResourceMeta::new(uri, "osm", 3600);
        if let Some(q) = wikidata {
            doc.attributes.insert("wikidata".into(), q.into());
        }
        Subject {
            id: "x".into(),
            uri: uri.into(),
            status: "ok".into(),
            type_name: Some("Place".into()),
            doc: Some(doc),
            keys: vec![],
            first_seen_at: None,
            candidates: vec![],
        }
    }

    pub fn context(routes: Vec<(&str, u16, &'static str, Vec<u8>)>) -> Context {
        let (egress, _) = crate::sources::fixture::egress(routes);
        Context {
            egress,
            config: Default::default(),
        }
    }

    /// Every recorded lookup answer, by its request URL (a redirect's body is its `Location`),
    /// plus `extra` routes for requests made differently from the recording.
    pub fn recorded(extra: Vec<(String, &str)>) -> Context {
        recorded_but_busy(extra, &[])
    }

    /// As `recorded`, with `busy` URLs answering 503.
    pub fn recorded_but_busy(extra: Vec<(String, &str)>, busy: &[&str]) -> Context {
        // Every directory's provenance: the routes of every family this build has.
        let mut provenance = serde_json::Map::new();
        for dir in dirs() {
            let raw = std::fs::read(dir.join("provenance.json")).expect("provenance");
            let entries: serde_json::Map<String, Value> = serde_json::from_slice(&raw).unwrap();
            provenance.extend(entries);
        }
        let provenance = Value::Object(provenance);
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let mut routes: Vec<(String, u16, &'static str, Vec<u8>)> = vec![];
        for entry in provenance.as_object().unwrap().values() {
            let status = entry["status"].as_u64().unwrap() as u16;
            let kind = leak(
                entry["content_type"]
                    .as_str()
                    .unwrap_or("text/html")
                    .to_owned(),
            );
            let body = match (entry["location"].as_str(), entry["file"].as_str()) {
                (Some(location), _) => location.as_bytes().to_vec(),
                (None, Some(file)) => read(file),
                (None, None) => vec![],
            };
            routes.push((
                entry["url"].as_str().unwrap().to_owned(),
                status,
                kind,
                body,
            ));
        }
        for (url, like) in extra {
            let entry = &provenance[like];
            let kind = leak(entry["content_type"].as_str().unwrap().to_owned());
            routes.push((
                url,
                entry["status"].as_u64().unwrap() as u16,
                kind,
                read(entry["file"].as_str().unwrap()),
            ));
        }
        for url in busy {
            routes.push((url.to_string(), 503, "text/html", vec![]));
        }
        context(
            routes
                .iter()
                .map(|(u, s, k, b)| (u.as_str(), *s, *k, b.clone()))
                .collect(),
        )
    }

    pub fn at(uri: &str) -> Subject {
        Subject {
            doc: None,
            ..subject(uri, None)
        }
    }

    pub fn sites(found: &also_on::Found) -> Vec<String> {
        found
            .links
            .iter()
            .map(|l| format!("{} {}", l.site, l.uri))
            .collect()
    }

    pub fn keys(found: &also_on::Found) -> Vec<&str> {
        found.keys.iter().map(|k| k.key.as_str()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Link-derived text may hold any character: no link or id check may slice a string inside
    /// one (each family checks its own the same way).
    #[test]
    fn a_multibyte_character_anywhere_in_a_link_never_panics() {
        for s in fixture::multibyte_spellings(&["https://www.wikidata.org/wiki/Q7024", "Q7024"]) {
            wikidata::qid(&s);
            wikidata::wikidata_item(&s);
            service_name(&s);
        }
    }

    /// Wikidata's `maxlag` comes with 200: the item's read is a retry, and the next ask fetches
    /// again instead of reading the error from the cache for an hour. An ID Wikidata says it
    /// does not know is an answer: no item.
    #[tokio::test(start_paused = true)]
    async fn a_wikidata_error_sent_with_200_is_a_retry_and_is_asked_again() {
        let url = hubs::wikidata::entities_lookup(&["Q243".to_owned()]);
        let context = |body: &[u8]| {
            let (egress, recorded) = crate::sources::fixture::egress(vec![(
                url.as_str(),
                200,
                "application/json",
                body.to_vec(),
            )]);
            let cx = Context {
                egress,
                config: Default::default(),
            };
            (cx, recorded)
        };
        let (cx, recorded) =
            context(br#"{"error":{"code":"maxlag","info":"Waiting for a database server"}}"#);
        for _ in 0..2 {
            let error = item(&cx, "Q243").await.unwrap_err();
            assert!(error.downcast_ref::<RetryLater>().is_some(), "{error:#}");
            tokio::time::advance(Duration::from_secs(2)).await;
        }
        assert_eq!(recorded.asked().len(), 2);
        let (cx, _) = context(br#"{"error":{"code":"no-such-entity","info":"no such entity"}}"#);
        assert!(item(&cx, "Q243").await.unwrap().is_none());
    }

    #[test]
    fn search_keys() {
        for (namespace, value, key) in [
            ("osm", "node/240109189", "osm:node/240109189"),
            ("doi", "10.1038/NATURE12373", "doi:10.1038/nature12373"),
        ] {
            assert_eq!(
                search_key(namespace, value).as_deref(),
                Some(key),
                "{namespace}:{value}"
            );
        }
        for (namespace, value) in [
            ("osm", "area/1"),
            ("osm", "node/01"),
            ("isbn", "1"),
            ("nonesuch", "1"),
        ] {
            assert_eq!(search_key(namespace, value), None, "{namespace}:{value}");
        }
    }

    #[test]
    fn statuses() {
        assert_eq!(body(200, b"x", &[404]).unwrap(), Some(&b"x"[..]));
        assert_eq!(body(404, b"x", &[404]).unwrap(), None);
        assert!(body(429, b"x", &[404]).is_err());
        assert!(body(500, b"x", &[404]).is_err());
        assert!(body(404, b"x", &[]).is_err());
    }

    #[test]
    fn encoding() {
        assert_eq!(encode("a/b c?d"), "a%2Fb%20c%3Fd");
        assert_eq!(encode_path("10.1000/x<y>"), "10.1000/x%3Cy%3E");
        assert_eq!(encode("Stardew_Valley-1.5~"), "Stardew_Valley-1.5~");
    }

    #[test]
    fn found_deduplicates() {
        let mut f = Found::default();
        f.push_key(Key::new("doi", "10.1/x"));
        f.push_key(Key::new("doi", "10.1/x"));
        f.push_link(Link::new("A", "https://a/", "x"));
        f.push_link(Link::new("B", "https://a/", "y"));
        assert_eq!((f.keys.len(), f.links.len()), (1, 1));
        assert_eq!(f.keys[0].to_string(), "doi:10.1/x");
    }

    /// OpenStreetMap, Wikidata and DOI are named here, an object's own page only; each family
    /// tests the names of its own services.
    #[test]
    fn a_service_card_has_its_plain_name() {
        for (uri, name) in [
            (
                "https://www.openstreetmap.org/node/240109189",
                Some("OpenStreetMap"),
            ),
            ("https://www.openstreetmap.org/about", None),
            ("https://www.wikidata.org/wiki/Q64", Some("Wikidata")),
            ("doi:10.1038/nature12373", Some("DOI")),
            ("https://doi.org/10.1038/nature12373", Some("DOI")),
            ("https://example.org/", None),
            ("https://doi.org/", None),
            ("https://www.openstreetmap.org/user/someone", None),
        ] {
            assert_eq!(service_name(uri), name, "{uri}");
        }
    }

    /// A card's `site`: the source's own name where a source reads the link, whatever its read
    /// stored; else the name the read gave, cleaned; else the also-on sources' name; else the host
    /// without `www.`. A host is never taken for a name.
    #[test]
    fn a_card_names_its_source_else_its_page_else_its_bare_host() {
        let host = |u: &str| {
            Url::parse(u)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
        };
        for (uri, doc_site, want) in [
            // 3: the source's own name, over the host its read stored.
            ("https://x.com/jack/status/20", Some("x.com"), "X"),
            ("https://twitter.com/jack/status/20", None, "X"),
            ("https://www.sec.gov/Archives/edgar/data/2103612/000110465926000959/0001104659-26-000959-index.htm", Some("www.sec.gov"), "SEC.gov"),
            ("https://bsky.app/profile/bsky.app/post/3mxzez2m7wk2r", Some("bsky.app"), "Bluesky"),
            ("https://stacker.news/items/1596515", Some("stacker.news"), "Stacker News"),
            ("https://www.instagram.com/p/C2vXx0yPvYq/", Some("instagram.com"), "Instagram"),
            ("https://gitlab.com/inkscape/inkscape", Some("gitlab.com"), "GitLab"),
            // An event platform's feed.
            ("https://calendar.google.com/calendar/ical/abc%40group.calendar.google.com/public/basic.ics", Some("calendar.google.com"), "Google Calendar"),
            // A source of many sites names none: its host, without `www.`.
            ("https://delvingbitcoin.org/t/unspendable-keys-in-descriptors/304", Some("delvingbitcoin.org"), "delvingbitcoin.org"),
            ("https://salsa.debian.org/debian/apt", Some("salsa.debian.org"), "salsa.debian.org"),
            // 4: the page's own name wins over the also-on sources' one.
            ("https://www.themoviedb.org/movie/603-the-matrix", Some("The Movie Database"), "The Movie Database"),
            ("https://example.org/a", Some("  Example \u{200B}Site\u{202E}\n "), "Example Site"),
            // 5: a page that names no site takes the also-on sources' name.
            ("https://www.netflix.com/title/80057281", Some("www.netflix.com"), "Netflix"),
            ("https://letterboxd.com/film/arrival-2016/", Some("letterboxd.com"), "Letterboxd"),
            ("https://pca.st/itunes/1200361736", None, "Pocket Casts"),
            // 6: the host without `www.`; a name that only spells the host is none.
            ("https://www.privacyguides.org/en/tools/", Some("www.privacyguides.org"), "privacyguides.org"),
            ("https://www.privacyguides.org/en/", Some("privacyguides.org"), "privacyguides.org"),
            // A brand in its own letter case is a name, though it spells the host.
            ("https://crypto.com/", Some("Crypto.com"), "Crypto.com"),
            ("https://crates.io/crates/serde", Some(""), "crates.io"),
            ("https://www.example.com/", Some("\u{200B} \u{FEFF}"), "example.com"),
        ] {
            assert_eq!(site(uri, doc_site, host(uri).as_deref()).as_deref(), Some(want), "{uri}");
        }
        // The source's name is the host's: a page it does not read on that host has it too.
        for (uri, want) in [
            ("https://x.com/home", "X"),
            (
                "https://calendar.google.com/calendar/embed?src=abc%40group.calendar.google.com",
                "Google Calendar",
            ),
            ("https://www.icloud.com/calendar/", "iCloud"),
            ("https://eur-lex.europa.eu/homepage.html", "EUR-Lex"),
        ] {
            assert_eq!(
                site(uri, None, host(uri).as_deref()).as_deref(),
                Some(want),
                "{uri}"
            );
        }
        assert_eq!(host_source_site("WWW.SEC.GOV."), Some("SEC.gov"));
        assert_eq!(host_source_site("gitlab.com"), Some("GitLab"));
        assert_eq!(host_source_site("salsa.debian.org"), None);
        // A service under one path of a host that serves others names only the links it reads.
        assert_eq!(host_source_site("www.google.com"), None);
        assert_eq!(
            site(
                "https://www.google.com/search?q=x",
                None,
                Some("www.google.com")
            )
            .as_deref(),
            Some("google.com")
        );
        assert_eq!(host_source_site("delvingbitcoin.org"), None);
        assert_eq!(host_source_site("notcalendar.google.com.example"), None);
        // A pubky object stays its app's, and a link a service's URL names its service's.
        assert_eq!(
            site("pubky://k/pub/loopky/decks/1", Some("x"), None).as_deref(),
            Some("loopky")
        );
        assert_eq!(
            site(
                "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC",
                Some("Spotify"),
                Some("open.spotify.com")
            )
            .as_deref(),
            Some("Spotify")
        );
    }

    #[test]
    fn a_site_name_is_plain_trimmed_capped_and_never_a_host() {
        assert_eq!(
            site_name(" A\u{00AD}cme\t\u{2066}Co\u{2069}  ", None).as_deref(),
            Some("Acme Co")
        );
        assert_eq!(site_name("\u{E000}", None), None);
        let long = "Bitkit | Bitcoin & Lightning Wallet for Android & iOS, and more and more";
        let cut = site_name(long, None).unwrap();
        assert_eq!(
            cut,
            "Bitkit | Bitcoin & Lightning Wallet for Android & iOS, and more"
        );
        assert_eq!(
            site_name(&"ä".repeat(100), None).unwrap().chars().count(),
            SITE_NAME_CAP
        );
        // Cut before a space: no trailing space.
        let spaced = format!("{} b", "a".repeat(SITE_NAME_CAP - 1));
        assert_eq!(
            site_name(&spaced, None).unwrap(),
            "a".repeat(SITE_NAME_CAP - 1)
        );
        for (name, host) in [
            ("www.example.org", "www.example.org"),
            ("example.org", "www.example.org"),
            ("example.org", "EXAMPLE.org"),
            ("example.org", "example.org."),
        ] {
            assert_eq!(site_name(name, Some(host)), None, "{name} on {host}");
        }
        assert_eq!(
            site_name("example.org", Some("blog.example.org")).as_deref(),
            Some("example.org")
        );
    }

    /// The facet's one name per host, by the same order as a card's: the same input always gives
    /// the same name, and a host nothing names is its bare host.
    #[test]
    fn a_host_has_one_name() {
        assert_eq!(
            host_site("x.com", &["https://x.com/a/status/1"], Some("x.com")),
            "X"
        );
        // A host its source reads is named after it whatever the page.
        assert_eq!(host_site("x.com", &["https://x.com/home"], None), "X");
        assert_eq!(
            host_site(
                "calendar.google.com",
                &["https://calendar.google.com/calendar/embed?src=abc%40group.calendar.google.com"],
                None
            ),
            "Google Calendar"
        );
        assert_eq!(
            host_site(
                "www.netflix.com",
                &["https://www.netflix.com/title/80057281"],
                None
            ),
            "Netflix"
        );
        assert_eq!(
            host_site(
                "www.themoviedb.org",
                &["https://www.themoviedb.org/movie/603"],
                Some("The Movie Database")
            ),
            "The Movie Database"
        );
        assert_eq!(
            host_site(
                "www.privacyguides.org",
                &["https://www.privacyguides.org/en/"],
                None
            ),
            "privacyguides.org"
        );
        assert_eq!(
            host_site("www.example.org", &[], Some(" Example ")),
            "Example"
        );
        assert_eq!(
            host_site("www.example.org", &[], Some("example.org")),
            "example.org"
        );
        assert_eq!(
            host_site("www.example.org", &[], Some("Example.org")),
            "Example.org"
        );
    }

    /// Every official source that reads links names its service, unless it is a source of many
    /// sites, whose cards keep their own names; every name is already as a card shows it. The
    /// event platforms that name themselves do so plainly, and those whose reads give no page
    /// (a calendar feed, an API) on one service's own hosts all do.
    #[test]
    fn every_source_names_its_site() {
        const MANY: &[&str] = &[
            "discourse",
            "forgejo",
            "gitlab",
            "mastodon",
            "open_food_facts",
            "public_inbox",
            "stack_exchange",
        ];
        for source in crate::sources::REGISTRY {
            for example in source.examples() {
                if !source.reads(example.uri) {
                    continue;
                }
                match source.site(example.uri) {
                    Some(name) => assert_eq!(
                        site_name(name, None).as_deref(),
                        Some(name),
                        "{}",
                        source.name()
                    ),
                    None => assert!(
                        MANY.contains(&source.name()),
                        "{} names no site for {}",
                        source.name(),
                        example.uri
                    ),
                }
            }
        }
        for d in crate::event::adapters::definitions() {
            if let Some(name) = &d.site {
                assert_eq!(site_name(name, None).as_ref(), Some(name), "{}", d.id);
            }
        }
        for id in [
            "einundzwanzig",
            "btcmap",
            "google_ics",
            "icloud",
            "outlook",
            "proton",
        ] {
            assert!(
                crate::event::adapters::definition(id)
                    .unwrap()
                    .site
                    .is_some(),
                "{id}"
            );
        }
    }

    /// Every parser takes any answer: JSON of the wrong shape, other types or no JSON at all is an
    /// error or nothing, never a panic (a panic would end the also-on run). Each family checks
    /// its own parsers the same way.
    #[test]
    fn no_parser_panics_on_a_malformed_answer() {
        for (_, raw) in fixture::malformed_answers() {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(raw) {
                let _ = wikidata::entities(v.clone());
                let _ = wikidata::best_values(&v, "P402");
            }
        }
    }
}
