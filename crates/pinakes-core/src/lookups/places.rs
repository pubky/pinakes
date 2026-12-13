//! Places: an OSM object and its Wikidata item when both point at each other, and the BTC Map
//! merchant page for an OSM object, joined on `osm_id` from the BTC Map places sync.
//!
//! Coordinates never join anything.
use super::{body, encode, plain, wikidata, Found, Key, Link, Request};
use crate::links::osm::parse_id;
use crate::model::OsmId;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

pub fn key(osm: &OsmId) -> Key {
    Key::new("osm", &osm.key())
}

/// The Q-id of an OSM `wikidata=*` tag, only when it names exactly one item.
pub fn wikidata_tag(tag: &str) -> Option<&str> {
    wikidata::qid(tag)
}

/// The Wikidata property that names OSM objects of this type.
fn osm_property(osm: &OsmId) -> Option<&'static str> {
    match osm.osm_type.as_str() {
        "node" => Some("P11693"),
        "way" => Some("P10689"),
        "relation" => Some("P402"),
        _ => None,
    }
}

/// Whether an OSM object tagged `wikidata=<tag>` is named back by the item fetched for that
/// tag: the item is the tagged one (not a redirect target) and one of its best-rank OSM
/// statements names this object.
pub fn names(osm: &OsmId, tag: &str, item: &Value) -> bool {
    let Some(qid) = wikidata_tag(tag) else {
        return false;
    };
    let id = osm.id.to_string();
    item["id"] == qid
        && osm_property(osm)
            .is_some_and(|pid| wikidata::best_values(item, pid).contains(&id.as_str()))
}

/// The OSM objects an item's best-rank statements name, of every type (`node/1`, `way/2`).
pub fn objects(item: &Value) -> std::collections::BTreeSet<String> {
    [("node", "P11693"), ("way", "P10689"), ("relation", "P402")]
        .into_iter()
        .flat_map(|(kind, pid)| {
            wikidata::best_values(item, pid)
                .into_iter()
                .map(move |id| format!("{kind}/{id}"))
        })
        .collect()
}

/// Whether an OSM object and its tagged item point at each other one to one: the item names
/// this object back and no other OSM object (Berlin's item names a node and a relation, so
/// neither is the item's one object).
pub fn mutual(osm: &OsmId, tag: &str, item: &Value) -> bool {
    // A malformed statement names no object (`kind/` and digits).
    let valid = |o: &str| {
        o.split_once('/')
            .is_some_and(|(_, id)| crate::lookups::digits(id))
    };
    names(osm, tag, item) && crate::hubs::wikidata::only(objects(item), &osm.key(), valid)
}

/// What a place card takes from its item: the item's place links when the item names the
/// object back, and both keys only when the two are one to one.
pub fn from_item(osm: &OsmId, tag: &str, item: &Value) -> Found {
    let mut found = Found::default();
    if !names(osm, tag, item) {
        return found;
    }
    if mutual(osm, tag, item) {
        found.push_key(key(osm));
        found.push_key(wikidata::key(tag));
    }
    for link in wikidata::links(item, wikidata::PLACE) {
        found.push_link(link);
    }
    found
}

/// Tripadvisor's country sites, after `tripadvisor.`.
const TRIPADVISOR: &[&str] = &[
    "com", "co.uk", "ca", "com.au", "co.nz", "ie", "in", "de", "at", "ch", "fr", "be", "it", "es",
    "pt", "nl", "dk", "se", "fi", "jp", "com.br", "com.mx", "com.ar", "cl", "co", "com.sg",
    "com.my", "com.ph", "co.id", "co.za", "com.tr", "gr", "ru", "com.hk", "com.tw", "co.kr",
];

/// The Wikidata property a place's page on a map or review site names, its value, and the
/// site: Google Maps (`?cid=`), Apple Maps (`?auid=`) and Yelp by the place table's links
/// (`wikidata::PLACE`), Google Maps also by the CID in a place link's feature ID
/// (`/maps/place/…/data=…!1s0x…:0x…`, `?ftid=0x…:0x…`, on any of Google's domains:
/// `geo::google_cid`), and Tripadvisor by the location number in any of its pages' names
/// (`…-d188151-…`, on any of its country sites), which is all its property holds.
pub fn place_page(uri: &str) -> Option<(&'static str, String, &'static str)> {
    let url = super::web_url(uri)?;
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.trim_start_matches("www.");
    let tripadvisor = host
        .strip_prefix("tripadvisor.")
        .is_some_and(|site| TRIPADVISOR.contains(&site));
    if tripadvisor {
        let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
        let [page] = segments.as_slice() else {
            return None;
        };
        let (kind, rest) = page.strip_suffix(".html")?.split_once("-g")?;
        if !matches!(
            kind,
            "Attraction_Review" | "Restaurant_Review" | "Hotel_Review" | "ShowUserReviews"
        ) {
            return None;
        }
        let number = rest.split('-').find_map(|part| part.strip_prefix('d'))?;
        return (plain(number, 12, |c| c.is_ascii_digit()) && !number.starts_with('0'))
            .then(|| ("P3134", number.to_owned(), "Tripadvisor"));
    }
    if let Some(cid) = crate::resolver::geo::google_cid(uri) {
        return Some(("P3749", cid, "Google Maps"));
    }
    wikidata::PLACE
        .iter()
        .filter(|p| p.site != "Tripadvisor")
        .find_map(|p| p.value_in(uri).map(|value| (p.pid, value, p.site)))
}

/// The BTC Map fields the places sync asks for.
const BTCMAP_FIELDS: &str = "id,osm_id,osm_url,name,updated_at,deleted_at";

/// One page of the BTC Map places sync: places changed at or after `updated_since` (RFC 3339),
/// deleted ones included so the caller can drop them.
pub fn btcmap_sync_request(updated_since: &str, limit: u32) -> Option<Request> {
    chrono::DateTime::parse_from_rfc3339(updated_since).ok()?;
    Request::get(&format!(
        "https://api.btcmap.org/v4/places?fields={BTCMAP_FIELDS}&updated_since={}\
         &limit={}&include_deleted=true",
        encode(updated_since),
        limit.clamp(1, 5000)
    ))
}

/// A BTC Map place from the sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BtcmapPlace {
    /// The OSM object, when the place has one.
    pub osm: Option<OsmId>,
    pub updated_at: String,
    pub deleted: bool,
}
impl BtcmapPlace {
    /// The merchant page, `btcmap.org/merchant/{type}:{id}`.
    pub fn link(&self) -> Option<Link> {
        let osm = self.osm.as_ref()?;
        (!self.deleted).then(|| {
            Link::new(
                "BTC Map",
                format!("https://btcmap.org/merchant/{}:{}", osm.osm_type, osm.id),
                "btcmap",
            )
        })
    }
}

#[derive(Deserialize)]
struct RawPlace {
    osm_id: Option<String>,
    updated_at: String,
    deleted_at: Option<String>,
}

/// `node:123` (BTC Map's `osm_id`) as an OSM object.
fn btcmap_osm(value: &str) -> Option<OsmId> {
    let (kind, id) = value.split_once(':')?;
    if !matches!(kind, "node" | "way" | "relation") || !plain(id, 20, |c| c.is_ascii_digit()) {
        return None;
    }
    parse_id(&format!("https://www.openstreetmap.org/{kind}/{id}"))
}

/// A page of the places sync, in the order served.
pub fn parse_btcmap_places(status: u16, raw: &[u8]) -> Result<Vec<BtcmapPlace>> {
    let raw = body(status, raw, &[])?.context("no body")?;
    let places: Vec<RawPlace> = serde_json::from_slice(raw)?;
    Ok(places
        .into_iter()
        .map(|p| BtcmapPlace {
            osm: p.osm_id.as_deref().and_then(btcmap_osm),
            updated_at: p.updated_at,
            deleted: p.deleted_at.is_some_and(|d| !d.is_empty()),
        })
        .collect())
}

/// Where the next sync page starts: the latest `updated_at` on this page. Rows that share it
/// come again on the next page, so the caller keys places by their OSM object.
pub fn btcmap_next_since(places: &[BtcmapPlace]) -> Option<&str> {
    places
        .iter()
        .filter_map(|p| Some((chrono::DateTime::parse_from_rfc3339(&p.updated_at).ok()?, p)))
        .max_by_key(|(at, _)| *at)
        .map(|(_, p)| p.updated_at.as_str())
}

/// The sync time just past `since` (one millisecond, BTC Map's resolution).
pub fn btcmap_after(since: &str) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(since).ok()? + chrono::Duration::milliseconds(1);
    Some(
        at.to_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
}

/// This family in the lookups' table ([`super::FAMILIES`]).
pub struct Lookups;
impl super::Family for Lookups {
    #[cfg(any(test, feature = "test-util"))]
    fn name(&self) -> &'static str {
        "places"
    }
    fn sources(&self) -> Vec<std::sync::Arc<dyn crate::also_on::Source>> {
        vec![
            std::sync::Arc::new(also_on::OsmWikidata),
            std::sync::Arc::new(also_on::WikidataOsm),
            std::sync::Arc::new(also_on::WikidataPlaces),
            std::sync::Arc::new(also_on::Btcmap),
        ]
    }
}

/// The also-on sources that run these lookups: each fetches through the egress (its policy,
/// budgets and shared discovery cache), hands the answer to this module's parsers, and reports
/// keys and derived links.
/// The item's Wikipedia editions in `wikipedia.rs`'s order (preferred languages first), then its
/// other encyclopedias.
fn editions(hub: &crate::hubs::wikidata::Item) -> Vec<crate::also_on::Link> {
    let none = crate::wikipedia::Article {
        lang: String::new(),
        title: String::new(),
        canonical: String::new(),
    };
    let (mut wikipedia, others): (Vec<_>, Vec<_>) = crate::wikipedia::found(hub, &none)
        .links
        .into_iter()
        .partition(|l| l.site.starts_with("Wikipedia"));
    wikipedia.extend(others);
    wikipedia
}

/// The forms of key the places sources record (`also_on::Source::key_forms`).
pub const KEY_FORMS: &[(&str, &str)] = &[("osm", "node/240109189"), ("wikidata", "Q42")];
pub mod also_on {
    use super::editions;
    use crate::{
        also_on::{self, Context, Source, Subject},
        lookups::{get, item, places, send, wikidata as items, wikidata::wikidata_item},
        model::{Credit, CreditField, CreditProvider, ResourceMeta},
        resolver::RetryLater,
    };
    use anyhow::Result;
    use async_trait::async_trait;
    use serde_json::Value;

    /// The `wikidata=` tag of an OSM object's card, when it names one item.
    fn osm_tag(subject: &Subject) -> Option<String> {
        let tag = subject.doc.as_ref()?.attributes.get("wikidata")?;
        places::wikidata_tag(tag.trim()).map(str::to_owned)
    }

    /// An OSM object tagged `wikidata=Q…` whose item names it back: the item's Wikidata page,
    /// official website, maps and Wikipedia editions as derived links, and both keys when the item
    /// names no other OSM object.
    pub struct OsmWikidata;

    #[async_trait]
    impl Source for OsmWikidata {
        fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
            crate::lookups::places::KEY_FORMS
        }
        fn id(&self) -> &'static str {
            "osm_wikidata"
        }
        fn applies(&self, subject: &Subject) -> bool {
            crate::links::osm::parse_id(&subject.uri).is_some() && osm_tag(subject).is_some()
        }
        async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<also_on::Found> {
            // Nothing found while the card shows what this source filled: it is read again, so it
            // loses it now rather than when its rows expire.
            let gone = || also_on::Found {
                reread: subject.doc.as_ref().is_some_and(filled),
                ..Default::default()
            };
            let (Some(osm), Some(qid)) =
                (crate::links::osm::parse_id(&subject.uri), osm_tag(subject))
            else {
                return Ok(gone());
            };
            let Some((raw, hub)) = item(cx, &qid).await? else {
                return Ok(gone());
            };
            if !places::names(&osm, &qid, &raw) {
                return Ok(gone());
            }
            let found = places::from_item(&osm, &qid, &raw).into_also_on("wikidata");
            let mut links = vec![also_on::Link::new(
                format!("https://www.wikidata.org/wiki/{qid}"),
                "Wikidata",
                "wikidata",
            )];
            // The place links first, then the Wikipedia editions in their preferred order.
            links.extend(found.links);
            let editions = editions(&hub);
            let (mut facts, unread) = item_facts(cx, &subject.uri, &raw, &editions).await;
            facts.push(also_on::Fact::new("item", qid.as_str()));
            facts.retain(also_on::valid_fact);
            links.extend(editions);
            // The card is read again now when what it would take changed. Not after a partial
            // read: the rows recorded before stay, so the card would take the same again.
            let reread = !unread
                && subject.doc.as_ref().is_some_and(|doc| {
                    let mut after = doc.clone();
                    self.fill_card(&facts, &mut after);
                    (&after.image, &after.description, &after.credits)
                        != (&doc.image, &doc.description, &doc.credits)
                });
            Ok(also_on::Found {
                keys: found.keys,
                links,
                facts,
                reread,
                // Commons, a Wikipedia or Wikidata's labels did not answer: what was read stands,
                // nothing recorded before goes, and the run comes back.
                retry_after: unread.then_some(std::time::Duration::from_secs(300)),
                keep_stored: if unread {
                    also_on::Keep::All
                } else {
                    also_on::Keep::Nothing
                },
                ..Default::default()
            })
        }
        fn fills(&self) -> &'static [&'static str] {
            FILLS
        }
        /// An OpenStreetMap object's card without an image or a description of its own takes its
        /// item's image (Commons, credited to its author under its licence) and its Wikipedia
        /// summary (credited to Wikipedia's contributors, CC BY-SA 4.0), after taking out the
        /// ones it took before: on an OSM card a Commons image or a Wikipedia text is only ever
        /// this source's. Only while the object's `wikidata` tag still names the item the facts
        /// are of, and only from one reading: a field whose facts hold two values (rows of two
        /// readings kept after a partial one) is not filled.
        fn fill_card(&self, facts: &[also_on::Fact], doc: &mut ResourceMeta) -> bool {
            if crate::links::osm::parse_id(&doc.url).is_none() {
                return false;
            }
            let fields: Vec<CreditField> = doc
                .credits
                .iter()
                .filter(|c| ours(c))
                .map(|c| c.field)
                .collect();
            for field in fields {
                doc.clear(field);
            }
            doc.credits.retain(|c| !ours(c));
            // The one value of a fact; `Err` when the facts hold several.
            let one = |name: &str| -> Result<Option<String>, ()> {
                let mut values = facts.iter().filter(|f| f.name == name).map(|f| &f.value);
                match (values.next(), values.next()) {
                    (first, None) => Ok(first.cloned()),
                    _ => Err(()),
                }
            };
            let tag = doc.attributes.get("wikidata").map(|t| t.trim().to_owned());
            if one("item")
                .ok()
                .flatten()
                .is_none_or(|item| Some(item) != tag)
            {
                return false;
            }
            let mut wrote = false;
            let image = (|| {
                let (url, page, license) =
                    (one("image")?, one("image_page")?, one("image_license")?);
                let (author, license_url) = (one("image_author")?, one("image_license_url")?);
                Ok::<_, ()>((url, page, license, author, license_url))
            })();
            if let (None, Ok((Some(url), Some(page), Some(license), author, license_url))) =
                (&doc.image, image)
            {
                // A licence that asks for its author is never shown without one.
                let credit = (author.is_some() || UNATTRIBUTED.contains(&license.as_str()))
                    .then(|| {
                        Credit {
                            field: CreditField::Image,
                            provider: CreditProvider::WikimediaCommons,
                            source_url: full_url(&page),
                            author,
                            license,
                            license_url: license_url.map(|u| full_url(&u)),
                            lang: None,
                            excerpted: false,
                            modified: false,
                            subject: None,
                        }
                        .bounded()
                    })
                    .flatten();
                if let Some(credit) = credit {
                    doc.image = Some(full_url(&url));
                    doc.credits.push(credit);
                    wrote = true;
                }
            }
            let summary =
                (|| Ok::<_, ()>((one("summary")?, one("summary_page")?, one("summary_lang")?)))();
            if let (None, Ok((Some(text), Some(page), Some(lang)))) = (&doc.description, summary) {
                let credit = Credit {
                    field: CreditField::Description,
                    provider: CreditProvider::Wikipedia,
                    source_url: full_url(&page),
                    author: Some("Wikipedia contributors".into()),
                    license: crate::music_enrichment::WIKIPEDIA_LICENSE.0.into(),
                    license_url: Some(crate::music_enrichment::WIKIPEDIA_LICENSE.1.into()),
                    lang: Some(lang),
                    // A summary is the article's first paragraphs, cut further when long.
                    excerpted: true,
                    modified: false,
                    subject: None,
                }
                .bounded();
                if let Some(credit) =
                    credit.filter(|_| !crate::capability::contains_credential(&text))
                {
                    doc.description = Some(text);
                    doc.credits.push(credit);
                    wrote = true;
                }
            }
            wrote
        }
    }

    /// The facts an OSM card fills itself with ([`OsmWikidata::fill_card`]): the item they are
    /// of, its image with its credit, its summary with its credit.
    const FILLS: &[&str] = &[
        "item",
        "image",
        "image_page",
        "image_author",
        "image_license",
        "image_license_url",
        "summary",
        "summary_lang",
        "summary_page",
    ];
    /// The longest summary a fact holds (bytes).
    const SUMMARY_CAP: usize = 512;
    /// The licences `wikimedia::free_file` accepts without an author.
    const UNATTRIBUTED: &[&str] = &["CC0-1.0", "public-domain"];

    /// Whether a credit is of a value this source fills ([`OsmWikidata::fill_card`]).
    fn ours(c: &Credit) -> bool {
        matches!(
            (c.field, c.provider),
            (CreditField::Image, CreditProvider::WikimediaCommons)
                | (CreditField::Description, CreditProvider::Wikipedia)
        )
    }
    /// Whether an OSM card shows a value this source filled.
    fn filled(doc: &ResourceMeta) -> bool {
        crate::links::osm::parse_id(&doc.url).is_some() && doc.credits.iter().any(ours)
    }

    /// A URL as a fact holds it: its percent-encoded UTF-8 (a file or article name in Cyrillic,
    /// Greek or CJK takes three times the bytes encoded) as the characters, when parsing that
    /// back gives the very URL ([`full_url`]); else as it is.
    fn short_url(url: &str) -> String {
        let bytes = url.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let hex = |at: usize| {
                bytes
                    .get(at + 1..at + 3)
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
            };
            // Only escapes of bytes over 0x7f: an escaped ASCII character stays escaped.
            match (bytes[i], hex(i)) {
                (b'%', Some(b)) if b >= 0x80 => {
                    out.push(b);
                    i += 3;
                }
                (b, _) => {
                    out.push(b);
                    i += 1;
                }
            }
        }
        match String::from_utf8(out) {
            Ok(short) if full_url(&short) == url && !short.chars().any(char::is_control) => short,
            _ => url.to_owned(),
        }
    }
    /// A URL from a fact ([`short_url`]) as a link: its characters percent-encoded again.
    fn full_url(fact: &str) -> String {
        url::Url::parse(fact).map_or_else(|_| fact.to_owned(), |u| u.to_string())
    }
    /// Text on one line, as a fact holds it: each line trimmed, empty ones dropped, joined
    /// with "; " (Commons gives an author of a derived work on two lines).
    fn one_line(text: &str) -> String {
        text.lines()
            .map(|l| l.chars().filter(|c| !c.is_control()).collect::<String>())
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// What an OSM object's item gives its card as facts: its own (`wikipedia::Extra::OsmPlace`), its
    /// image (`P18`, read on Commons with its licence: `wikimedia::credited_image`) and the summary
    /// of its English Wikipedia article, else of its first edition in `editions`' order. Whether a
    /// service did not answer (then its part is missing).
    async fn item_facts(
        cx: &Context,
        subject: &str,
        raw: &Value,
        editions: &[also_on::Link],
    ) -> (Vec<also_on::Fact>, bool) {
        use crate::{wikimedia::Found as Read, wikipedia::Extra};
        let mut facts = vec![];
        let mut unread = false;
        let wanted = crate::wikipedia::extra_items(raw, Extra::OsmPlace);
        let labels = if wanted.is_empty() {
            Default::default()
        } else {
            match crate::hubs::wikidata::labels(&cx.egress, &wanted).await {
                Ok(labels) => labels,
                Err(_) => {
                    unread = true;
                    Default::default()
                }
            }
        };
        for (name, value) in crate::wikipedia::item_extra_facts(raw, &labels, Extra::OsmPlace) {
            facts.push(also_on::Fact::new(name, value));
        }
        let file = crate::hubs::wikidata::best(&raw["claims"]["P18"])
            .into_iter()
            .find_map(|s| s["datavalue"]["value"].as_str())
            .and_then(crate::wikimedia::file_name);
        if let Some(file) = file {
            let width = cx.config.web.music_image_width;
            match crate::wikimedia::credited_image(&cx.egress, &file, width, subject).await {
                Read::Value(url, credit) => {
                    let mut image = vec![
                        also_on::Fact::new("image", short_url(&url)),
                        also_on::Fact::new("image_page", short_url(&credit.source_url)),
                        also_on::Fact::new("image_license", credit.license),
                    ];
                    if let Some(author) = credit.author.as_deref().map(one_line) {
                        image.push(also_on::Fact::new("image_author", author));
                    }
                    if let Some(url) = credit.license_url {
                        image.push(also_on::Fact::new("image_license_url", short_url(&url)));
                    }
                    // An image some fact of which a fact can't hold is none: never half a credit.
                    if image.iter().all(also_on::valid_fact) {
                        facts.extend(image);
                    }
                }
                Read::Missing => {}
                Read::Unread => unread = true,
            }
        }
        let page = editions
            .iter()
            .find(|l| l.site == "Wikipedia (en)")
            .or_else(|| editions.iter().find(|l| l.site.starts_with("Wikipedia (")))
            .map(|l| l.uri.clone());
        if let Some(page) = page {
            match crate::music_enrichment::article_summary(&cx.egress, &page).await {
                // A summary that carries a credential is never stored, not even as a fact.
                Read::Value(text, _) if crate::capability::contains_credential(&text) => {}
                Read::Value(text, credit) => {
                    // One paragraph: a line break is a space (a fact holds no control character).
                    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    let (text, _) = crate::music_enrichment::excerpt(&text, SUMMARY_CAP);
                    let mut summary = vec![
                        also_on::Fact::new("summary", text),
                        also_on::Fact::new("summary_page", short_url(&credit.source_url)),
                    ];
                    if let Some(lang) = credit.lang {
                        summary.push(also_on::Fact::new("summary_lang", lang));
                    }
                    if summary.iter().all(also_on::valid_fact) {
                        facts.extend(summary);
                    }
                }
                Read::Missing => {}
                Read::Unread => unread = true,
            }
        }
        (facts, unread)
    }

    /// The one OSM object an item names: its OSM relation (P402) when it has exactly one, else its
    /// only OSM link of any type (P402, P11693 node, P10689 way).
    pub fn osm_object(item: &Value) -> Option<(&'static str, String)> {
        let ids = |pid: &str| -> Vec<String> {
            items::best_values(item, pid)
                .into_iter()
                .filter(|v| crate::lookups::digits(v))
                .map(str::to_owned)
                .collect()
        };
        // Each the one value (`hubs::wikidata::single`): its valid values, each counted once.
        let relations = ids("P402");
        if let Some(id) = crate::hubs::wikidata::single(relations.clone(), |_| true) {
            return Some(("relation", id));
        }
        crate::hubs::wikidata::single(
            relations
                .into_iter()
                .map(|id| ("relation", id))
                .chain(ids("P11693").into_iter().map(|id| ("node", id)))
                .chain(ids("P10689").into_iter().map(|id| ("way", id))),
            |_| true,
        )
    }

    /// A Wikidata item, or a Wikipedia article about one, that names one OSM object: the object on
    /// OpenStreetMap as a derived link.
    pub struct WikidataOsm;

    impl WikidataOsm {
        /// The item: from a Wikidata link, a key another source found, or the article's own
        /// Wikipedia (the request `wikipedia.rs` makes, so the two share its cache).
        async fn qid(cx: &Context, subject: &Subject) -> Result<Option<String>> {
            if let Some(qid) = wikidata_item(&subject.uri) {
                return Ok(Some(qid));
            }
            if let Some(qid) = subject.start_keys_in("wikidata").find_map(items::qid) {
                return Ok(Some(qid.to_owned()));
            }
            let Some(article) = crate::wikipedia::parse(&subject.uri) else {
                return Ok(None);
            };
            let url = crate::wikipedia::item_lookup(&article)?;
            let (status, body) = get(cx, url.as_str(), "wikipedia_busy").await?;
            // Only an article its Wikipedia does not have, or one without an item, is "none".
            crate::wikipedia::item_answer(status, &body)
        }
    }

    #[async_trait]
    impl Source for WikidataOsm {
        fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
            crate::lookups::places::KEY_FORMS
        }
        fn id(&self) -> &'static str {
            "wikidata_osm"
        }
        fn applies(&self, subject: &Subject) -> bool {
            crate::links::osm::parse_id(&subject.uri).is_none()
                && (wikidata_item(&subject.uri).is_some()
                    || crate::wikipedia::parse(&subject.uri).is_some()
                    || subject.start_keys_in("wikidata").next().is_some())
        }
        async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<also_on::Found> {
            let Some(qid) = Self::qid(cx, subject).await? else {
                return Ok(also_on::Found::default());
            };
            let Some((raw, _)) = item(cx, &qid).await? else {
                return Ok(also_on::Found::default());
            };
            let links = osm_object(&raw)
                .map(|(kind, id)| {
                    also_on::Link::new(
                        format!("https://www.openstreetmap.org/{kind}/{id}"),
                        "OpenStreetMap",
                        "wikidata",
                    )
                })
                .into_iter()
                .collect();
            Ok(also_on::Found {
                links,
                ..Default::default()
            })
        }
    }

    /// A place's page on a map or review site (`places::place_page`): the one Wikidata item
    /// carrying the page's value (read back and compared exactly; several are ambiguous and give
    /// nothing), its Q-id as key when the item carries no other value for the page's site, and
    /// as links its one OSM object (when it names exactly one), its Wikidata page, other place
    /// links and Wikipedia editions. The OSM object is never a key: the item's claim is one-way
    /// (the object is not read, and may tag another item), and where the object names the item
    /// back it already carries the Q-id key (`osm_wikidata`).
    pub struct WikidataPlaces;

    #[async_trait]
    impl Source for WikidataPlaces {
        fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
            crate::lookups::places::KEY_FORMS
        }
        fn id(&self) -> &'static str {
            "wikidata_places"
        }
        fn applies(&self, subject: &Subject) -> bool {
            places::place_page(&subject.uri).is_some()
        }
        async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<also_on::Found> {
            let Some((pid, value, own)) = places::place_page(&subject.uri) else {
                return Ok(also_on::Found::default());
            };
            // An answer over its read's cap is no answer: asking again would read the same megabytes.
            let hub = match crate::hubs::wikidata::item_with(&cx.egress, pid, &value).await {
                Err(error) if crate::resolver::egress::over_cap(&error) => None,
                Ok(crate::hubs::wikidata::Found::One(hub)) => Some(hub),
                Ok(_) => None,
                Err(error) => return Err(error),
            };
            let Some(hub) = hub else {
                return Ok(also_on::Found::default());
            };
            let Some((raw, hub)) = item(cx, &hub.qid).await? else {
                return Ok(also_on::Found::default());
            };
            let mut found = crate::lookups::Found::default();
            // An item naming several pages on this site is not this one page's.
            if crate::hubs::wikidata::only_value(&hub, pid, &value, |v| {
                items::accepts(items::PLACE, pid, v)
            }) {
                found.push_key(items::key(&hub.qid));
            }
            // The item's OSM objects with a valid id (a malformed statement names none): its one
            // object, when it names exactly one, is a link.
            let objects: Vec<crate::model::OsmId> = places::objects(&raw)
                .iter()
                .filter_map(|object| {
                    let (kind, id) = object.split_once('/')?;
                    let valid = crate::lookups::digits(id);
                    Some(crate::model::OsmId {
                        osm_type: kind.to_owned(),
                        id: id.parse().ok().filter(|_| valid)?,
                    })
                })
                .collect();
            let mut links = vec![];
            if let [osm] = objects.as_slice() {
                links.push(also_on::Link::new(
                    format!("https://www.openstreetmap.org/{}", osm.key()),
                    "OpenStreetMap",
                    "wikidata",
                ));
            }
            links.push(also_on::Link::new(
                format!("https://www.wikidata.org/wiki/{}", hub.qid),
                "Wikidata",
                "wikidata",
            ));
            let found = found.into_also_on("wikidata");
            links.extend(
                items::links(&raw, items::PLACE)
                    .into_iter()
                    .map(|l| also_on::Link::new(l.uri, l.site, l.via))
                    .filter(|l| l.site != own),
            );
            links.extend(editions(&hub));
            Ok(also_on::Found {
                keys: found.keys,
                links,
                ..Default::default()
            })
        }
    }

    /// BTC Map's places by OSM object, from its keyless sync (`updated_since`, deleted places
    /// included), kept in memory and brought up to date at most hourly.
    #[derive(Default)]
    struct BtcmapIndex {
        places: std::collections::HashSet<String>,
        since: Option<String>,
        synced: Option<std::time::Instant>,
    }

    static BTCMAP: std::sync::LazyLock<tokio::sync::Mutex<BtcmapIndex>> =
        std::sync::LazyLock::new(Default::default);

    /// Rows per sync page (each about 200 bytes, so a page stays under the body limit).
    const BTCMAP_PAGE: u32 = 2000;

    /// Rows per page when a full page's places all changed at one instant.
    const BTCMAP_PAGE_MAX: u32 = 4000;

    /// Pages per lookup; a longer first sync continues on the next lookup.
    const BTCMAP_PAGES: usize = 25;

    const BTCMAP_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

    impl BtcmapIndex {
        async fn sync(&mut self, cx: &Context) -> Result<()> {
            if self.synced.is_some_and(|at| at.elapsed() < BTCMAP_EVERY) {
                return Ok(());
            }
            let mut limit = BTCMAP_PAGE;
            for _ in 0..BTCMAP_PAGES {
                let since = self
                    .since
                    .clone()
                    .unwrap_or_else(|| "2010-01-01T00:00:00Z".to_owned());
                let request = places::btcmap_sync_request(&since, limit)
                    .ok_or_else(|| anyhow::anyhow!("invalid sync time {since}"))?;
                let f = send(cx, &request, "btcmap_busy").await?;
                let page = places::parse_btcmap_places(f.status, &f.body)?;
                for place in &page {
                    if let Some(osm) = &place.osm {
                        if place.deleted {
                            self.places.remove(&osm.key());
                        } else {
                            self.places.insert(osm.key());
                        }
                    }
                }
                let next = places::btcmap_next_since(&page).map(str::to_owned);
                // A short page is the last; a full one never is, more may follow.
                if page.len() < limit as usize {
                    self.since = next.or(self.since.take());
                    self.synced = Some(std::time::Instant::now());
                    return Ok(());
                }
                if next.is_some() && next == self.since {
                    // Every place on the page changed at that instant: a larger page, then past it.
                    if limit < BTCMAP_PAGE_MAX {
                        limit = BTCMAP_PAGE_MAX;
                        continue;
                    }
                    let past = places::btcmap_after(&since)
                        .ok_or_else(|| anyhow::anyhow!("invalid sync time {since}"))?;
                    tracing::warn!(%since, "more BTC Map places changed at one instant than a page holds; some are skipped");
                    self.since = Some(past);
                    continue;
                }
                self.since = next;
            }
            Ok(())
        }
    }

    /// An OSM object that BTC Map lists: its merchant page, which names that one object
    /// (`btcmap.org/merchant/{type}:{id}`). Both carry the object's own `osm:` key, so a tagged
    /// merchant link joins the object.
    pub struct Btcmap;

    #[async_trait]
    impl Source for Btcmap {
        fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
            crate::lookups::places::KEY_FORMS
        }
        /// A merchant page only: `/merchant/{node|way|relation}:{id}`.
        fn service_name(&self, host: &str, url: &url::Url) -> Option<&'static str> {
            let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
            (host == "btcmap.org"
                && matches!(
                    segments.as_slice(),
                    ["merchant", object] if object.split_once(':').is_some_and(|(kind, id)| {
                        matches!(kind, "node" | "way" | "relation") && crate::lookups::digits(id)
                    })
                ))
            .then_some("BTC Map")
        }
        fn id(&self) -> &'static str {
            "btcmap"
        }
        fn applies(&self, subject: &Subject) -> bool {
            crate::links::osm::parse_id(&subject.uri).is_some()
        }
        fn ttl(&self) -> std::time::Duration {
            std::time::Duration::from_secs(7 * 86_400)
        }
        async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<also_on::Found> {
            let Some(osm) = crate::links::osm::parse_id(&subject.uri) else {
                return Ok(also_on::Found::default());
            };
            let mut index = BTCMAP.lock().await;
            index.sync(cx).await?;
            if index.synced.is_none() {
                // The first sync is still under way: come back for the rest.
                return Err(RetryLater {
                    class: "btcmap_sync",
                    seconds: 60,
                }
                .into());
            }
            let place = places::BtcmapPlace {
                osm: Some(osm.clone()),
                updated_at: String::new(),
                deleted: false,
            };
            let Some(link) = index
                .places
                .contains(&osm.key())
                .then(|| place.link())
                .flatten()
            else {
                return Ok(also_on::Found::default());
            };
            let key = places::key(&osm);
            let mut found = crate::lookups::Found {
                keys: vec![key.clone()],
                links: vec![link],
            }
            .into_also_on("btcmap");
            found.links = found
                .links
                .into_iter()
                .map(|l| l.keyed(key.as_str()))
                .collect();
            Ok(found)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::lookups::fixture::{
            at, context, keys, read, recorded, recorded_but_busy, subject, JSON,
        };

        fn entity(q: &str) -> String {
            crate::hubs::wikidata::entities_lookup(&[q.to_owned()])
        }

        /// A malformed OSM statement names no object: it costs only that, the Q-id is still a key,
        /// and a valid OSM statement beside it still names the item's one object, as a link.
        #[tokio::test(start_paused = true)]
        async fn a_malformed_osm_statement_costs_only_the_osm_link() {
            let search = "https://www.wikidata.org/w/api.php?action=query&list=search&srsearch=haswbstatement%3AP3134%3D188151&srlimit=5&format=json";
            let item = |keep_way: bool| {
                let mut v: serde_json::Value =
                    serde_json::from_slice(&read("wikidata-q243.json")).unwrap();
                let claims = &mut v["entities"]["Q243"]["claims"];
                claims["P402"] = serde_json::json!([{"mainsnak": {"snaktype": "value", "property": "P402",
                    "datavalue": {"value": "12a", "type": "string"}, "datatype": "external-id"},
                    "type": "statement", "rank": "normal"}]);
                if !keep_way {
                    claims.as_object_mut().unwrap().remove("P10689");
                }
                serde_json::to_vec(&v).unwrap()
            };
            let page = at("https://www.tripadvisor.com/Attraction_Review-g187147-d188151-Reviews-Eiffel_Tower-Paris_Ile_de_France.html");
            for keep_way in [false, true] {
                let cx = context(vec![
                    (search, 200, JSON, read("wikidata-search-p3134-188151.json")),
                    (&entity("Q243"), 200, JSON, item(keep_way)),
                ]);
                let found = WikidataPlaces.lookup(&cx, &page).await.unwrap();
                assert_eq!(keys(&found), ["wikidata:Q243"], "{keep_way}");
                assert_eq!(
                    found
                        .links
                        .iter()
                        .any(|l| l.uri == "https://www.openstreetmap.org/way/5013364"),
                    keep_way
                );
            }
        }

        /// An item that names two Tripadvisor locations is not either page's: no key comes from
        /// it, and what else the item names stays as links.
        #[tokio::test(start_paused = true)]
        async fn an_item_with_two_values_on_the_site_gives_no_item_key() {
            let search = "https://www.wikidata.org/w/api.php?action=query&list=search&srsearch=haswbstatement%3AP3134%3D188151&srlimit=5&format=json";
            let mut v: serde_json::Value =
                serde_json::from_slice(&read("wikidata-q243.json")).unwrap();
            v["entities"]["Q243"]["claims"]["P3134"]
                .as_array_mut()
                .unwrap()
                .push(
                    serde_json::json!({"mainsnak": {"snaktype": "value", "property": "P3134",
                    "datavalue": {"value": "188152", "type": "string"}, "datatype": "external-id"},
                    "type": "statement", "rank": "normal"}),
                );
            let cx = context(vec![
                (search, 200, JSON, read("wikidata-search-p3134-188151.json")),
                (&entity("Q243"), 200, JSON, serde_json::to_vec(&v).unwrap()),
            ]);
            let page = at("https://www.tripadvisor.com/Attraction_Review-g187147-d188151-Reviews-Eiffel_Tower-Paris_Ile_de_France.html");
            let found = WikidataPlaces.lookup(&cx, &page).await.unwrap();
            assert!(keys(&found).is_empty(), "{:?}", keys(&found));
            assert!(found.links.iter().any(|l| l.site == "Wikidata"));
            assert!(found.links.iter().any(|l| l.site == "OpenStreetMap"));
        }

        /// The Eiffel Tower's Tripadvisor page on the German site finds its item by the location
        /// number alone: the item's Q-id is its key, and its OSM, Wikidata, Google Maps, Yelp and
        /// Wikipedia pages are links, never Tripadvisor itself. The item names one OSM way, a
        /// one-way claim: a link, no `osm:` key.
        #[tokio::test(start_paused = true)]
        async fn a_tripadvisor_page_reaches_its_place_through_wikidata() {
            let cx = recorded(vec![]);
            let page = at("https://www.tripadvisor.de/Attraction_Review-g187147-d188151-Reviews-Eiffelturm-Paris_Ile_de_France.html");
            assert!(WikidataPlaces.applies(&page));
            let found = WikidataPlaces.lookup(&cx, &page).await.unwrap();
            assert_eq!(keys(&found), ["wikidata:Q243"]);
            let sites: Vec<&str> = found.links.iter().map(|l| l.site.as_str()).collect();
            assert_eq!(
                sites[..4],
                ["OpenStreetMap", "Wikidata", "Google Maps", "Yelp"]
            );
            assert!(
                sites.iter().any(|s| s.starts_with("Wikipedia")),
                "{sites:?}"
            );
            assert!(!sites.contains(&"Tripadvisor"));
            assert_eq!(
                found.links[0].uri,
                "https://www.openstreetmap.org/way/5013364"
            );
            // A value nobody recorded finds no item and gives nothing.
            let other = at("https://www.yelp.com/biz/no-such-place-pinakes");
            assert!(WikidataPlaces.applies(&other));
            let none = WikidataPlaces.lookup(&cx, &other).await.unwrap();
            assert!(none.keys.is_empty() && none.links.is_empty());
        }

        #[tokio::test(start_paused = true)]
        async fn a_tagged_osm_object_named_back_by_its_item() {
            let cx = context(vec![(
                &entity("Q64"),
                200,
                JSON,
                read("wikidata-q64.json.gz"),
            )]);
            let node = subject("https://www.openstreetmap.org/node/240109189", Some("Q64"));
            assert!(OsmWikidata.applies(&node));
            let found = OsmWikidata.lookup(&cx, &node).await.unwrap();
            // Berlin's item names this node and relation 62422 (P402): not one to one, so links
            // only, and neither object joins the item.
            assert!(found.keys.is_empty());
            let sites: Vec<&str> = found.links.iter().map(|l| l.site.as_str()).collect();
            assert_eq!(
                &sites[..6],
                [
                    "Wikidata",
                    "Official website",
                    "Google Maps",
                    "Apple Maps",
                    "Tripadvisor",
                    "Wikipedia (en)"
                ]
            );
            assert_eq!(found.links[0].uri, "https://www.wikidata.org/wiki/Q64");
            assert_eq!(found.links[1].uri, "https://www.berlin.de/");
            assert_eq!(sites[6], "Wikipedia (de)");
            assert!(found.links.iter().all(|l| l.via == "wikidata"));

            let relation = subject("https://www.openstreetmap.org/relation/62422", Some("Q64"));
            let found = OsmWikidata.lookup(&cx, &relation).await.unwrap();
            assert!(found.keys.is_empty());
            assert_eq!(found.links[0].uri, "https://www.wikidata.org/wiki/Q64");

            // An object tagged with an item that does not name it back: nothing.
            let other = subject("https://www.openstreetmap.org/node/1", Some("Q64"));
            assert_eq!(
                OsmWikidata.lookup(&cx, &other).await.unwrap(),
                Default::default()
            );
            // Untagged, or a tag that names no single item: the source does not apply.
            assert!(!OsmWikidata.applies(&subject("https://www.openstreetmap.org/node/1", None)));
            assert!(!OsmWikidata.applies(&subject(
                "https://www.openstreetmap.org/node/1",
                Some("Q64;Q90")
            )));
            assert!(!OsmWikidata.applies(&subject("https://example.org/", Some("Q64"))));
        }

        /// A tagged object its item names back takes the item's facts, its Commons image and its
        /// English Wikipedia summary, each credited, when its card has none of its own; a card
        /// with its own keeps it, and a card that is no OSM object takes nothing.
        #[tokio::test(start_paused = true)]
        async fn a_tagged_object_takes_its_items_image_summary_and_facts() {
            let cx = recorded(vec![]);
            let museum = subject(
                "https://www.openstreetmap.org/relation/3768127",
                Some("Q685038"),
            );
            let found = OsmWikidata.lookup(&cx, &museum).await.unwrap();
            assert_eq!(keys(&found), ["osm:relation/3768127", "wikidata:Q685038"]);
            assert!(found.retry_after.is_none(), "{found:?}");
            let fact = |name: &str| {
                found
                    .facts
                    .iter()
                    .find(|f| f.name == name)
                    .map(|f| f.value.as_str())
            };
            assert_eq!(fact("inception"), Some("1819"));
            assert!(fact("heritage").is_some_and(|h| !h.is_empty()));
            assert_eq!(fact("architect"), None);
            // A fact holds a URL's characters; the card's link is encoded again.
            assert!(fact("image").unwrap().contains("Kunsthaus_Zürich"));
            assert_eq!(fact("item"), Some("Q685038"));
            assert_eq!(fact("image_license"), Some("CC-BY-SA-3.0"));
            assert_eq!(fact("image_author"), Some("Roland zh"));
            assert_eq!(fact("summary_lang"), Some("en"));
            assert!(fact("summary")
                .unwrap()
                .starts_with("The Kunsthaus Zürich is an art museum"));
            assert!(fact("summary").unwrap().len() <= SUMMARY_CAP);
            assert!(found.reread);

            let mut doc = museum.doc.clone().unwrap();
            assert!(OsmWikidata.fill_card(&found.facts, &mut doc));
            assert_eq!(doc.image, fact("image").map(full_url));
            assert!(doc
                .image
                .as_deref()
                .unwrap()
                .contains("Kunsthaus_Z%C3%BCrich"));
            assert_eq!(doc.description.as_deref(), fact("summary"));
            let credit = |field| doc.credits.iter().find(|c| c.field == field).unwrap();
            let image = credit(CreditField::Image).clone();
            assert_eq!(image.provider, CreditProvider::WikimediaCommons);
            assert_eq!(image.license, "CC-BY-SA-3.0");
            assert!(image
                .source_url
                .starts_with("https://commons.wikimedia.org/wiki/File:"));
            let text = credit(CreditField::Description).clone();
            assert_eq!(
                (text.provider, text.lang.as_deref(), text.excerpted),
                (CreditProvider::Wikipedia, Some("en"), true)
            );
            assert_eq!(
                text.source_url,
                "https://en.wikipedia.org/wiki/Kunsthaus_Z%C3%BCrich"
            );
            // Filled again from the same facts: the same card; from none: what it took goes.
            let again = doc.clone();
            assert!(OsmWikidata.fill_card(&found.facts, &mut doc));
            let json = |d: &crate::model::ResourceMeta| serde_json::to_value(d).unwrap();
            assert_eq!(json(&doc), json(&again));
            assert!(!OsmWikidata.fill_card(&[], &mut doc));
            assert!(doc.image.is_none() && doc.description.is_none() && doc.credits.is_empty());
            // A card with its own image keeps it and takes the summary only.
            doc.image = Some("https://example.org/own.jpg".into());
            assert!(OsmWikidata.fill_card(&found.facts, &mut doc));
            assert_eq!(doc.image.as_deref(), Some("https://example.org/own.jpg"));
            assert_eq!(doc.credits.len(), 1);
            // A card that is no OSM object takes nothing and loses nothing.
            let mut web = crate::model::ResourceMeta::new("https://example.org/", "web", 60);
            web.image = Some("https://example.org/a.jpg".into());
            web.credits.push(image.clone());
            let before = web.clone();
            assert!(!OsmWikidata.fill_card(&found.facts, &mut web));
            assert_eq!(json(&web), json(&before));

            // Facts of another item than the object's tag names now, or two readings of one fact
            // (rows kept after a partial read): nothing is filled.
            let mut retagged = museum.doc.clone().unwrap();
            retagged.attributes.insert("wikidata".into(), "Q1".into());
            assert!(!OsmWikidata.fill_card(&found.facts, &mut retagged));
            let mut two = found.facts.clone();
            two.push(also_on::Fact::new("image_author", "Someone else"));
            let mut doc = museum.doc.clone().unwrap();
            assert!(OsmWikidata.fill_card(&two, &mut doc));
            assert!(doc.image.is_none() && doc.description.is_some());
            // A licence that asks for an author never shows without one; CC0 needs none.
            let mut anonymous: Vec<_> = found
                .facts
                .iter()
                .filter(|f| f.name != "image_author")
                .cloned()
                .collect();
            let mut doc = museum.doc.clone().unwrap();
            OsmWikidata.fill_card(&anonymous, &mut doc);
            assert!(doc.image.is_none());
            for f in anonymous.iter_mut().filter(|f| f.name == "image_license") {
                f.value = "CC0-1.0".into();
            }
            let mut doc = museum.doc.clone().unwrap();
            OsmWikidata.fill_card(&anonymous, &mut doc);
            assert!(doc.image.is_some());

            // A restaurant node its item names back: image and summary, no item facts but one date.
            let node = subject(
                "https://www.openstreetmap.org/node/4413997053",
                Some("Q6507158"),
            );
            let found = OsmWikidata.lookup(&cx, &node).await.unwrap();
            assert_eq!(keys(&found), ["osm:node/4413997053", "wikidata:Q6507158"]);
            let names: Vec<&str> = found.facts.iter().map(|f| f.name.as_str()).collect();
            assert!(
                names.contains(&"inception") && names.contains(&"image"),
                "{names:?}"
            );
            assert!(names.contains(&"summary"), "{names:?}");
        }

        /// A fact holds a URL's characters, three times shorter than their escapes, and gives the
        /// very URL back; an escaped ASCII character stays escaped. An author on two lines is one.
        #[test]
        fn urls_and_authors_as_facts_hold_them() {
            let encoded = "https://upload.wikimedia.org/wikipedia/commons/thumb/a/ab/%D0%A5%D1%80%D0%B0%D0%BC_%E6%9D%B1%28x%29.jpg/960px-%D0%A5%D1%80%D0%B0%D0%BC_%E6%9D%B1%28x%29.jpg?utm_source=commons.wikimedia.org";
            let short = short_url(encoded);
            assert_eq!(
                short,
                "https://upload.wikimedia.org/wikipedia/commons/thumb/a/ab/Храм_東%28x%29.jpg/960px-Храм_東%28x%29.jpg?utm_source=commons.wikimedia.org"
            );
            assert!(short.len() < encoded.len());
            assert_eq!(full_url(&short), encoded);
            // Bytes that are no UTF-8, or a URL the parser would write otherwise: as it is.
            for url in ["https://example.org/%FF%FE", "https://example.org/a b"] {
                assert_eq!(short_url(url), url);
            }
            assert_eq!(
                one_line("Original: <b>A</b>\n\n  Derivative work: B \n"),
                "Original: <b>A</b>; Derivative work: B"
            );
        }

        /// A card that shows what this source filled is read again when its object's item no
        /// longer gives it (the tag is gone, or names another item), so it loses it now.
        #[tokio::test(start_paused = true)]
        async fn a_filled_card_whose_item_is_gone_is_read_again() {
            let cx = context(vec![]);
            let mut node = subject("https://www.openstreetmap.org/node/1", Some("Q64"));
            let doc = node.doc.as_mut().unwrap();
            doc.image = Some("https://upload.wikimedia.org/x.jpg".into());
            doc.credits.push(crate::model::Credit {
                field: CreditField::Image,
                provider: CreditProvider::WikimediaCommons,
                source_url: "https://commons.wikimedia.org/wiki/File:X.jpg".into(),
                author: Some("A".into()),
                license: "CC-BY-4.0".into(),
                license_url: None,
                lang: None,
                excerpted: false,
                modified: false,
                subject: None,
            });
            assert!(OsmWikidata.lookup(&cx, &node).await.unwrap().reread);
            node.doc.as_mut().unwrap().credits.clear();
            assert!(!OsmWikidata.lookup(&cx, &node).await.unwrap().reread);
        }

        /// Commons or a Wikipedia that does not answer costs only its part: the keys and links
        /// stand, nothing recorded before goes, and the run comes back.
        #[tokio::test(start_paused = true)]
        async fn an_unread_image_or_summary_keeps_what_was_recorded() {
            let cx = recorded_but_busy(
                vec![],
                &["https://en.wikipedia.org/api/rest_v1/page/summary/Kunsthaus%5FZ%C3%BCrich"],
            );
            let museum = subject(
                "https://www.openstreetmap.org/relation/3768127",
                Some("Q685038"),
            );
            let found = OsmWikidata.lookup(&cx, &museum).await.unwrap();
            assert_eq!(keys(&found), ["osm:relation/3768127", "wikidata:Q685038"]);
            assert!(found.facts.iter().any(|f| f.name == "image"));
            assert!(!found.facts.iter().any(|f| f.name == "summary"));
            assert!(found.retry_after.is_some());
            assert_eq!(found.keep_stored, also_on::Keep::All);
        }

        #[tokio::test(start_paused = true)]
        async fn an_item_or_its_article_links_its_osm_object() {
            let wiki = "https://en.wikipedia.org/w/api.php?action=query&prop=pageprops&ppprop=wikibase_item&titles=Paris&redirects=1&format=json";
            let cx = context(vec![
                (&entity("Q90"), 200, JSON, read("wikidata-q90.json.gz")),
                (&entity("Q64"), 200, JSON, read("wikidata-q64.json.gz")),
                (wiki, 200, JSON, read("enwiki-pageprops-paris.json")),
            ]);
            for (uri, osm) in [
                (
                    "https://www.wikidata.org/wiki/Q90",
                    "https://www.openstreetmap.org/relation/7444",
                ),
                (
                    "https://en.wikipedia.org/wiki/Paris",
                    "https://www.openstreetmap.org/relation/7444",
                ),
                // Berlin names a node and a relation: the relation (P402) is the object.
                (
                    "https://www.wikidata.org/entity/Q64",
                    "https://www.openstreetmap.org/relation/62422",
                ),
            ] {
                let item = subject(uri, None);
                assert!(WikidataOsm.applies(&item), "{uri}");
                let found = WikidataOsm.lookup(&cx, &item).await.unwrap();
                assert_eq!(found.links.len(), 1, "{uri}");
                assert_eq!(
                    (found.links[0].uri.as_str(), found.links[0].site.as_str()),
                    (osm, "OpenStreetMap")
                );
                assert!(found.keys.is_empty());
            }
            // A key another source found is enough.
            let mut keyed = subject("https://example.org/paris", None);
            keyed.keys.push(("wikidata:Q90".into(), "wikipedia".into()));
            assert!(WikidataOsm.applies(&keyed));
            assert_eq!(
                WikidataOsm.lookup(&cx, &keyed).await.unwrap().links.len(),
                1
            );
            // An OSM object itself is the other source's.
            assert!(!WikidataOsm.applies(&subject(
                "https://www.openstreetmap.org/node/240109189",
                Some("Q64")
            )));
            assert!(!WikidataOsm.applies(&subject("https://example.org/", None)));
        }

        /// A Wikipedia that refuses or is busy is an error, so the run comes back; only an
        /// article its Wikipedia does not have names no item.
        #[tokio::test(start_paused = true)]
        async fn a_failed_article_read_is_an_error_and_a_missing_article_is_nothing() {
            let wiki = "https://en.wikipedia.org/w/api.php?action=query&prop=pageprops&ppprop=wikibase_item&titles=Paris&redirects=1&format=json";
            let article = subject("https://en.wikipedia.org/wiki/Paris", None);
            for (status, body) in [
                (403, &b"{}"[..]),
                (503, &b"{}"[..]),
                (
                    200,
                    &br#"{"error":{"code":"ratelimited","info":"slow down"}}"#[..],
                ),
            ] {
                let cx = context(vec![(wiki, status, JSON, body.to_vec())]);
                assert!(WikidataOsm.lookup(&cx, &article).await.is_err(), "{status}");
            }
            for (status, body) in [
                (404, &b"{}"[..]),
                (
                    200,
                    &br#"{"batchcomplete":"","query":{"pages":{"-1":{"ns":0,"title":"Paris","missing":""}}}}"#[..],
                ),
            ] {
                let cx = context(vec![(wiki, status, JSON, body.to_vec())]);
                assert_eq!(
                    WikidataOsm.lookup(&cx, &article).await.unwrap(),
                    Default::default(),
                    "{status}"
                );
            }
        }

        #[test]
        fn the_one_osm_object() {
            let item = |claims: Value| serde_json::json!({ "claims": claims });
            let claim = |v: &str| serde_json::json!({"rank": "normal", "mainsnak": {"snaktype": "value", "datavalue": {"value": v}}});
            assert_eq!(
                osm_object(&item(serde_json::json!({"P11693": [claim("5")]}))),
                Some(("node", "5".into()))
            );
            assert_eq!(
                osm_object(&item(
                    serde_json::json!({"P402": [claim("7")], "P11693": [claim("5")]})
                )),
                Some(("relation", "7".into()))
            );
            // Two of a kind, or two kinds without a relation: no single object.
            assert_eq!(
                osm_object(&item(serde_json::json!({"P402": [claim("7"), claim("8")]}))),
                None
            );
            assert_eq!(
                osm_object(&item(
                    serde_json::json!({"P11693": [claim("5")], "P10689": [claim("6")]})
                )),
                None
            );
            assert_eq!(
                osm_object(&item(serde_json::json!({"P11693": [claim("05")]}))),
                None
            );
            // The same relation twice is one (`hubs::wikidata::single`), and a value that is no
            // ID beside a valid one is left out first.
            assert_eq!(
                osm_object(&item(serde_json::json!({"P402": [claim("7"), claim("7")]}))),
                Some(("relation", "7".into()))
            );
            assert_eq!(
                osm_object(&item(
                    serde_json::json!({"P11693": [claim("5"), claim("05")]})
                )),
                Some(("node", "5".into()))
            );
            assert_eq!(
                wikidata_item("https://www.wikidata.org/wiki/Q90").as_deref(),
                Some("Q90")
            );
            assert_eq!(
                wikidata_item("https://m.wikidata.org/wiki/Q90").as_deref(),
                Some("Q90")
            );
            assert_eq!(
                wikidata_item("https://www.wikidata.org/wiki/Property:P402"),
                None
            );
            assert_eq!(wikidata_item("https://www.wikidata.org/wiki/Q090"), None);
        }

        /// A full page is never the last: places that changed at one instant past a page come on a
        /// larger page, and the sync then goes past that instant.
        #[tokio::test(start_paused = true)]
        async fn btcmap_sync_reads_past_a_full_page_of_one_instant() {
            let at = "2026-10-10T00:00:00.000Z";
            let rows = |ids: std::ops::Range<u64>, at: &str| {
                serde_json::to_vec(
                    &ids.map(|id| serde_json::json!({"id": id, "osm_id": format!("node:{id}"), "updated_at": at}))
                        .collect::<Vec<_>>(),
                )
                .unwrap()
            };
            let url = |since: &str, limit: u32| {
                places::btcmap_sync_request(since, limit)
                    .unwrap()
                    .url
                    .to_string()
            };
            let routes = [
                (url("2010-01-01T00:00:00Z", BTCMAP_PAGE), rows(1..2001, at)),
                // From that instant: the same full page, then a larger one, still all at it.
                (url(at, BTCMAP_PAGE), rows(1..2001, at)),
                (url(at, BTCMAP_PAGE_MAX), rows(1..4001, at)),
                (
                    url("2026-10-10T00:00:00.001Z", BTCMAP_PAGE_MAX),
                    rows(5000..5001, "2026-10-10T00:00:01.000Z"),
                ),
            ];
            let (egress, asked) = crate::sources::fixture::egress(
                routes
                    .iter()
                    .map(|(u, b)| (u.as_str(), 200, JSON, b.clone()))
                    .collect(),
            );
            let cx = Context {
                egress,
                config: Default::default(),
            };
            let mut index = BtcmapIndex::default();
            let synced = index.sync(&cx).await;
            assert!(synced.is_ok(), "{synced:?} {:?}", asked.asked());
            assert!(index.synced.is_some());
            assert_eq!(index.places.len(), 4001);
            assert!(index.places.contains("node/5000"));
            assert_eq!(index.since.as_deref(), Some("2026-10-10T00:00:01.000Z"));
        }

        #[tokio::test(start_paused = true)]
        async fn btcmap() {
            let cx = recorded(vec![(
                places::btcmap_sync_request("2010-01-01T00:00:00Z", BTCMAP_PAGE)
                    .unwrap()
                    .url
                    .into(),
                "btcmap-places",
            )]);
            let places: Vec<places::BtcmapPlace> =
                places::parse_btcmap_places(200, &read("btcmap-places.json")).unwrap();
            let listed = places
                .iter()
                .find(|p| !p.deleted && p.osm.is_some())
                .unwrap();
            let osm = listed.osm.as_ref().unwrap();
            let uri = format!("https://www.openstreetmap.org/{}/{}", osm.osm_type, osm.id);
            let found = Btcmap.lookup(&cx, &at(&uri)).await.unwrap();
            assert_eq!(found.links.len(), 1, "{uri}");
            // The merchant page names this one object: it and the object carry the object's key.
            let key = format!("osm:{}/{}", osm.osm_type, osm.id);
            assert_eq!(keys(&found), [key.as_str()]);
            assert_eq!(
                (found.links[0].uri.clone(), found.links[0].key.clone()),
                (
                    format!("https://btcmap.org/merchant/{}:{}", osm.osm_type, osm.id),
                    Some(key.clone())
                )
            );
            let found = Btcmap
                .lookup(&cx, &at("https://www.openstreetmap.org/node/1"))
                .await
                .unwrap();
            assert!(found.links.is_empty() && found.keys.is_empty());
        }

        /// No link or ID check of this family slices a string inside a multibyte character, and no
        /// parser panics on an answer it doesn't expect.
        #[test]
        fn spellings_and_answers_never_panic() {
            use crate::lookups::{fixture, places};
            for s in fixture::multibyte_spellings(&["https://example.com/", "Q7024"]) {
                places::wikidata_tag(&s);
            }
            for (status, raw) in fixture::malformed_answers() {
                let _ = places::parse_btcmap_places(status, raw);
            }
        }

        #[test]
        fn service_names() {
            assert_eq!(
                crate::lookups::service_name("https://btcmap.org/merchant/way:259338174"),
                Some("BTC Map")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookups::fixture;
    use std::collections::BTreeMap;

    /// A place's page on a map or review site names its Wikidata property and value: Tripadvisor
    /// by the location number on any of its country sites, the others by the place table's
    /// links.
    #[test]
    fn place_pages_name_their_property_and_value() {
        for (uri, found) in [
            (
                "https://www.tripadvisor.de/Attraction_Review-g187147-d188151-Reviews-Eiffelturm-Paris_Ile_de_France.html",
                Some(("P3134", "188151", "Tripadvisor")),
            ),
            (
                "https://www.tripadvisor.co.uk/Restaurant_Review-g188113-d1234567-Reviews-Name-Zurich.html",
                Some(("P3134", "1234567", "Tripadvisor")),
            ),
            (
                "https://www.google.com/maps?cid=10222232094831998944",
                Some(("P3749", "10222232094831998944", "Google Maps")),
            ),
            (
                "https://maps.apple.com/place?auid=123456789",
                Some(("P10046", "123456789", "Apple Maps")),
            ),
            (
                "https://www.yelp.com/biz/la-tour-eiffel-paris-4",
                Some(("P3108", "la-tour-eiffel-paris-4", "Yelp")),
            ),
            ("https://www.tripadvisor.de/Tourism-g187147-Paris_Ile_de_France-Vacations.html", None),
            ("https://www.tripadvisor.com/188151", None),
            ("https://www.tripadvisor.evil.example/Attraction_Review-g1-d2-Reviews-x.html", None),
            ("https://tripadvisor.xyz.com/Attraction_Review-g1-d2-Reviews-x.html", None),
            ("https://www.google.com/maps/place/Eiffel+Tower", None),
            // A place link's feature ID names its CID, on any of Google's domains.
            (
                "https://www.google.com/maps/place/Tour+Eiffel/data=!4m2!3m1!1s0x47e66e2964e34e2d:0x8ddca9ee380ef7e0",
                Some(("P3749", "10222232094831998944", "Google Maps")),
            ),
            (
                "https://www.google.com/maps/place/Eiffel+Tower/@48.8583701,2.2919064,17z/data=!3m1!4b1!4m6!3m5!1s0x47e66e2964e34e2d:0x8ddca9ee380ef7e0!8m2!3d48.8583701!4d2.2944813!16zL20vMDJqODE?entry=ttu",
                Some(("P3749", "10222232094831998944", "Google Maps")),
            ),
            (
                "https://www.google.com/maps/place/Falafel+M.+Sahyoun/@33.8904447,35.5066505,17z/data=!3m1!4b1!4m6!3m5!1s0x151f16e2123697fd:0x8e6626b678863990!8m2!3d33.8904447!4d35.5066505!16s%2Fg%2F1td7wffc?utm_source=mstt_1&coh=164777&entry=tt&shorturl=1",
                Some(("P3749", "10260931366158219664", "Google Maps")),
            ),
            (
                "https://www.google.de/maps/place/Tour+Eiffel/data=!4m2!3m1!1s0x47e66e2964e34e2d%3A0x8ddca9ee380ef7e0",
                Some(("P3749", "10222232094831998944", "Google Maps")),
            ),
            (
                "https://maps.google.com/maps?q=Tour+Eiffel&ftid=0x47e66e2964e34e2d:0x8ddca9ee380ef7e0",
                Some(("P3749", "10222232094831998944", "Google Maps")),
            ),
            // Not a Google domain, no feature ID, a street view's panorama, two places, a CID 0.
            ("https://www.google.evil.example/maps/place/X/data=!4m2!3m1!1s0x1:0x2", None),
            ("https://google.com.evil.example/maps/place/X/data=!4m2!3m1!1s0x1:0x2", None),
            ("https://www.google.com/search/place/X/data=!4m2!3m1!1s0x1:0x2", None),
            ("https://www.google.com/maps/@48.85,2.29,3a,75y,90t/data=!3m6!1e1!3m4!1sAF1QipN:x!2e0", None),
            ("https://www.google.com/maps/place/X/data=!1s0x1:0x2!1s0x1:0x3", None),
            ("https://www.google.com/maps/place/X/data=!1s0x1:0x0", None),
            ("https://www.google.com/maps/place/X/data=!1s0x1:0x12345678901234567", None),
        ] {
            let got = place_page(uri);
            assert_eq!(
                got.as_ref().map(|(p, v, s)| (*p, v.as_str(), *s)),
                found,
                "{uri}"
            );
        }
    }

    /// Only an object's own page on this family's services is named after the service; any
    /// other page there (a topic list, a search, a user's page, a page under an object) is not.
    #[test]
    fn only_an_objects_own_page_is_named_after_its_service() {
        for (uri, name) in [
            ("https://btcmap.org/merchant/way:259338174", Some("BTC Map")),
            ("https://btcmap.org/merchant/shop:1", None),
            ("https://btcmap.org/map", None),
        ] {
            assert_eq!(crate::lookups::service_name(uri), name, "{uri}");
        }
    }

    fn osm(s: &str) -> OsmId {
        parse_id(&format!("https://www.openstreetmap.org/{s}")).unwrap()
    }
    /// The `wikidata` tag of each object in the recorded Nominatim lookup.
    fn tags() -> BTreeMap<String, String> {
        let v: Value = serde_json::from_slice(&fixture::read("nominatim-places.json")).unwrap();
        v.as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    format!("{}/{}", p["osm_type"].as_str().unwrap(), p["osm_id"]),
                    p["extratags"]["wikidata"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn mutual_links() {
        let items = wikidata::entities(
            serde_json::from_slice(&fixture::read("wikidata-places.json.gz")).unwrap(),
        )
        .unwrap();
        let tags = tags();
        assert_eq!(tags["relation/2888417"], "Q7024");
        let lugano = from_item(
            &osm("relation/2888417"),
            &tags["relation/2888417"],
            &items["Q7024"],
        );
        // Lugano's item names its relation and a node: links, but neither object is the item.
        assert!(lugano.keys.is_empty());
        assert!(!mutual(&osm("relation/2888417"), "Q7024", &items["Q7024"]));
        assert_eq!(lugano.links[0].uri, "https://www.lugano.ch/");

        let museum = from_item(
            &osm("node/9984134345"),
            &tags["node/9984134345"],
            &items["Q153306"],
        );
        // The museum's item names this one node: one to one, both keys.
        assert_eq!(
            museum.keys.iter().map(Key::as_str).collect::<Vec<_>>(),
            ["osm:node/9984134345", "wikidata:Q153306"]
        );
        assert!(museum.links.iter().any(|l| l.site == "Yelp"));
        let archives = from_item(
            &osm("way/70417858"),
            &tags["way/70417858"],
            &items["Q38945047"],
        );
        assert_eq!(archives.keys[0].as_str(), "osm:way/70417858");
        assert!(archives.links.iter().any(|l| l.site == "Apple Maps"));

        // One side only: the item does not name this object, or the tag names another item.
        assert_eq!(
            from_item(&osm("relation/1"), "Q7024", &items["Q7024"]),
            Found::default()
        );
        assert_eq!(
            from_item(&osm("node/2888417"), "Q7024", &items["Q7024"]),
            Found::default()
        );
        assert_eq!(
            from_item(&osm("relation/2888417"), "Q153306", &items["Q7024"]),
            Found::default()
        );
        assert!(!mutual(
            &osm("relation/2888417"),
            "Q7024;Q1",
            &items["Q7024"]
        ));
    }

    #[test]
    fn btcmap_sync() {
        let r = btcmap_sync_request("2026-10-10T00:00:00Z", 500).unwrap();
        assert_eq!(
            r.url.as_str(),
            "https://api.btcmap.org/v4/places?fields=id,osm_id,osm_url,name,updated_at,deleted_at\
             &updated_since=2026-10-10T00%3A00%3A00Z&limit=500&include_deleted=true"
        );
        assert!(btcmap_sync_request("yesterday", 10).is_none());

        let places = parse_btcmap_places(200, &fixture::read("btcmap-places.json")).unwrap();
        assert_eq!(places.len(), 40);
        let live: Vec<_> = places.iter().filter_map(BtcmapPlace::link).collect();
        let deleted = places.iter().filter(|p| p.deleted).count();
        assert!(deleted > 0);
        assert_eq!(live.len() + deleted, places.len());
        let first = &places.iter().find(|p| !p.deleted).unwrap();
        let link = first.link().unwrap();
        let osm = first.osm.as_ref().unwrap();
        assert_eq!(
            link.uri,
            format!("https://btcmap.org/merchant/{}:{}", osm.osm_type, osm.id)
        );
        assert_eq!((link.site.as_str(), link.via), ("BTC Map", "btcmap"));
        assert_eq!(
            key(osm).as_str(),
            format!("osm:{}/{}", osm.osm_type, osm.id)
        );
        assert!(btcmap_next_since(&places).unwrap() >= places[0].updated_at.as_str());
        assert!(parse_btcmap_places(503, b"").is_err());
    }

    #[test]
    fn btcmap_osm_ids() {
        assert_eq!(btcmap_osm("way:42").unwrap().key(), "way/42");
        for bad in ["node:", "node:x", "area:1", "node/1", "node:1:2"] {
            assert!(btcmap_osm(bad).is_none(), "{bad}");
        }
    }
}
