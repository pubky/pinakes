//! Wikipedia articles: one canonical URL per article, and "also on" for the same article in
//! other languages and other encyclopedias.
//!
//! [`parse`] reads an article link from the URL alone: the mobile host, `index.php?title=…`
//! (also a revision with `oldid`), spaces and percent-encoding fold into
//! `https://{lang}.wikipedia.org/wiki/{Title}`, an alias (`alias::root`).
//!
//! An article's card comes from its REST summary ([`summary_card`]), so a long article whose page
//! exceeds the page cap still gets its title, first paragraph and image. The Wikidata item the
//! summary names fills in the rest ([`read_item`], [`apply_item`]): a more specific type by the
//! item's class, a point, and a few facts for its kind of thing.
//!
//! [`WikipediaSource`] asks the article's own Wikipedia for its Wikidata item (following
//! redirects), then lists that item's other Wikipedia editions and its Britannica, Stanford
//! Encyclopedia of Philosophy, Internet Encyclopedia of Philosophy, Scholarpedia and Namuwiki
//! entries, its Wikidata page and its official website, with the Q-id as key. Nothing is matched
//! by title across languages.
use crate::{
    also_on::{Found, Key, Link},
    hubs::{self, wikidata},
    model::ResourceMeta,
    resolver::egress::Egress,
};
use serde_json::Value;
use std::collections::BTreeMap;
use url::Url;

/// An article: its language edition, its title (with `_` for spaces) and its canonical URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Article {
    pub lang: String,
    pub title: String,
    pub canonical: String,
}

/// The Wikipedia article a URL names, if it is one.
pub fn parse(uri: &str) -> Option<Article> {
    let url = Url::parse(uri).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let lang = host.strip_suffix(".wikipedia.org")?;
    let lang = lang.strip_suffix(".m").unwrap_or(lang);
    let lang_ok = (2..=16).contains(&lang.len())
        && lang.as_bytes()[0].is_ascii_lowercase()
        && lang
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !matches!(lang, "www" | "m");
    if !lang_ok {
        return None;
    }
    let raw = match url.path() {
        "/w/index.php" => url
            .query_pairs()
            .find(|(k, _)| k == "title")
            .map(|(_, v)| v.into_owned())?,
        path => {
            let encoded = path.strip_prefix("/wiki/")?;
            percent_encoding::percent_decode_str(encoded)
                .decode_utf8()
                .ok()?
                .into_owned()
        }
    };
    let title = raw.trim().replace(' ', "_");
    if title.is_empty()
        || title.len() > 512
        || title
            .chars()
            .any(|c| c.is_control() || matches!(c, '#' | '<' | '>' | '[' | ']' | '{' | '}' | '|'))
        // MediaWiki allows no title a URL reads otherwise: a relative path (`.`, `../x`,
        // `a/./b`) or a percent-escape (`%41`).
        || relative(&title)
        || title
            .as_bytes()
            .windows(3)
            .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit())
    {
        return None;
    }
    let mut canonical = Url::parse(&format!("https://{lang}.wikipedia.org/")).ok()?;
    // A URL reads `\` as `/`: it is percent-encoded, so the link reads back as this title.
    canonical.set_path(&format!("/wiki/{}", title.replace('\\', "%5C")));
    // `?` in a title is part of it, not a query.
    let canonical = canonical.as_str().replace('?', "%3F");
    Some(Article {
        lang: lang.to_owned(),
        title,
        canonical,
    })
}

/// Whether a title is a relative path: `.` or `..`, or one of them as a `/`-separated part.
fn relative(title: &str) -> bool {
    title.split('/').any(|part| part == "." || part == "..")
}

/// The article's REST summary: its title, short description, first paragraph and thumbnail, a
/// few kilobytes however long the article is (a long article's page exceeds the page cap
/// before its JSON-LD).
pub fn summary_url(article: &Article) -> String {
    let title =
        percent_encoding::utf8_percent_encode(&article.title, percent_encoding::NON_ALPHANUMERIC);
    format!(
        "https://{}.wikipedia.org/api/rest_v1/page/summary/{title}",
        article.lang
    )
}
/// An article's card from its REST summary: an `Article` named by its title, described by its
/// first paragraph (or its short description), with its thumbnail, on `Wikipedia ({lang})`.
pub fn summary_card(uri: &str, article: &Article, v: &Value, ttl: u64) -> Option<ResourceMeta> {
    let title = v["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())?;
    let mut doc = ResourceMeta::new(uri, "wikipedia", ttl);
    doc.set_type("Article");
    doc.name = Some(title.to_owned());
    let text = |field: &str| {
        v[field]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
    };
    doc.description = text("extract").or_else(|| text("description")).map(|d| {
        if d.chars().count() > 600 {
            format!("{}…", d.chars().take(599).collect::<String>().trim_end())
        } else {
            d
        }
    });
    doc.image = v["thumbnail"]["source"]
        .as_str()
        .filter(|s| s.starts_with("https://"))
        .map(str::to_owned);
    doc.site = format!("Wikipedia ({})", article.lang);
    doc.attributes
        .insert("language".into(), article.lang.clone());
    Some(doc)
}

/// The Wikidata item an article's summary names (`wikibase_item`), if it names one.
pub fn summary_item(v: &Value) -> Option<String> {
    v["wikibase_item"].as_str().and_then(hubs::qid)
}

/// What an article's card takes from its Wikidata item: the item as Wikidata sends it, and the
/// labels of the items its facts name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ItemRead {
    pub entity: Value,
    pub labels: BTreeMap<String, String>,
    /// Whether the labels were read: `false` when the item was read but its labels were not (a
    /// busy Wikidata), so the facts that name items are missing from this reading.
    pub labels_read: bool,
}

/// Read item `qid` for an article's card ([`apply_item`]): the item with the request every
/// reader of Wikidata items makes (`hubs::wikidata::items`, so the `wikipedia` also-on source
/// reads the same answer from the cache), then the labels its facts need, in one request.
/// `None` when Wikidata has no such item, or it is over `limits.hub_body_bytes`; an error when
/// Wikidata did not answer (busy, refused, no JSON).
pub async fn read_item(egress: &Egress, qid: &str) -> anyhow::Result<Option<ItemRead>> {
    let Some(qid) = hubs::qid(qid) else {
        return Ok(None);
    };
    let answer = match wikidata::entities_answer(egress, std::slice::from_ref(&qid)).await {
        Err(error) if crate::resolver::egress::over_cap(&error) => return Ok(None),
        answer => answer?,
    };
    // A redirected ID answers as the item it redirects to.
    let Some(entity) = answer.and_then(|v| {
        v["entities"]
            .as_object()?
            .values()
            .find(|e| e.get("missing").is_none() && e["type"] == "item")
            .cloned()
    }) else {
        return Ok(None);
    };
    let wanted = label_items(&entity);
    let (labels, labels_read) = if wanted.is_empty() {
        (BTreeMap::new(), true)
    } else {
        match wikidata::labels(egress, &wanted).await {
            Ok(labels) => (labels, true),
            Err(error) => {
                tracing::debug!(
                    kind = crate::resolver::error_class(&error),
                    "Wikidata labels failed; the card's facts that name items wait"
                );
                (BTreeMap::new(), false)
            }
        }
    };
    Ok(Some(ItemRead {
        entity,
        labels,
        labels_read,
    }))
}

/// The card's type by its item: the item's first class (`P31`, best rank) in the Wikidata
/// catalogue's tables (`catalogue::wikidata::entity::item_type`), else `Place` for an item with a
/// point on Earth; `None` when neither says (the card stays an `Article`).
pub fn item_type(entity: &Value) -> Option<String> {
    let classes: Vec<String> = wikidata::best(&entity["claims"]["P31"])
        .into_iter()
        .filter_map(|s| hubs::qid(s["datavalue"]["value"]["id"].as_str()?))
        .collect();
    let point = crate::catalogue::wikidata::entity::point(entity).is_some();
    Some(crate::catalogue::wikidata::entity::item_type(
        &classes, None, point,
    ))
    .filter(|t| t != "Thing")
}

/// How a fact's values read: an item (its label) or a date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Item,
    Date,
}
/// One fact a card takes from its item: its name, the properties it reads (the first that has
/// a value that reads gives it), how they read, and the most values it keeps.
struct ItemFact {
    name: &'static str,
    properties: &'static [&'static str],
    kind: Kind,
    max: usize,
}
const fn fact(
    name: &'static str,
    properties: &'static [&'static str],
    kind: Kind,
    max: usize,
) -> ItemFact {
    ItemFact {
        name,
        properties,
        kind,
        max,
    }
}
/// A person's facts.
const PERSON: &[ItemFact] = &[
    fact("born", &["P569"], Kind::Date, 1),
    fact("died", &["P570"], Kind::Date, 1),
    fact("birthplace", &["P19"], Kind::Item, 1),
    fact("occupation", &["P106"], Kind::Item, 3),
];
/// An event's or an event series': when it started (a series: when it was first held), its date
/// (a one-off event), where, who organizes it and its sport.
const EVENT: &[ItemFact] = &[
    fact("started", &["P580", "P571"], Kind::Date, 1),
    fact("date", &["P585"], Kind::Date, 1),
    fact("country", &["P17"], Kind::Item, 2),
    fact("location", &["P276", "P131"], Kind::Item, 2),
    fact("organizer", &["P664"], Kind::Item, 2),
    fact("sport", &["P641"], Kind::Item, 3),
];
/// A place's facts.
const PLACE: &[ItemFact] = &[
    fact("country", &["P17"], Kind::Item, 2),
    fact("located_in", &["P131"], Kind::Item, 2),
];
/// An organization's facts.
const ORGANIZATION: &[ItemFact] = &[
    fact("founded", &["P571"], Kind::Date, 1),
    fact("country", &["P17"], Kind::Item, 2),
    fact("headquarters", &["P159"], Kind::Item, 1),
];
/// A creative work's facts (a film, a book, an album, a painting, a game).
const WORK: &[ItemFact] = &[
    fact("published", &["P577"], Kind::Date, 1),
    fact(
        "creator",
        &["P50", "P57", "P175", "P86", "P170", "P178"],
        Kind::Item,
        3,
    ),
    fact("genre", &["P136"], Kind::Item, 3),
];
/// The facts an OpenStreetMap object takes from the item its own `wikidata` tag names
/// (`lookups::places`, `osm_wikidata`): when it was built or founded, its heritage designations
/// and its architects.
const OSM_PLACE: &[ItemFact] = &[
    fact("inception", &["P571"], Kind::Date, 1),
    fact("heritage", &["P1435"], Kind::Item, 2),
    fact("architect", &["P84"], Kind::Item, 3),
];
/// The facts a book's edition takes from its work's item (`also_on::books`): its authors, genres,
/// series and when it was first published.
const BOOK: &[ItemFact] = &[
    fact("author", &["P50"], Kind::Item, 5),
    fact("genre", &["P136"], Kind::Item, 3),
    fact("series", &["P179"], Kind::Item, 1),
    fact("first_published", &["P577"], Kind::Date, 1),
];
/// The facts a MusicBrainz page takes from its entity's own item (`music_enrichment`): its
/// genres, when MusicBrainz gives none (more than a card shows: their labels may name one
/// genre twice, `music_sources::genres`).
const MUSIC: &[ItemFact] = &[fact(
    "genre",
    &["P136"],
    Kind::Item,
    2 * crate::music_sources::FILLED_GENRES,
)];
/// A card of another source that takes facts from an item ([`item_extra_facts`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extra {
    /// An OpenStreetMap object, from the item its own tag names: `inception` (P571, a date),
    /// `heritage` (P1435, up to two) and `architect` (P84, up to three).
    OsmPlace,
    /// A book, from its work's item: `author` (P50, up to five), `genre` (P136, up to three),
    /// `series` (P179) and `first_published` (P577, a date).
    Book,
    /// A MusicBrainz page, from its entity's own item: `genre` (P136, up to twenty).
    Music,
}
impl Extra {
    fn table(self) -> &'static [ItemFact] {
        match self {
            Self::OsmPlace => OSM_PLACE,
            Self::Book => BOOK,
            Self::Music => MUSIC,
        }
    }
}
/// The items whose labels a card's facts of `extra` name ([`item_extra_facts`]).
pub fn extra_items(entity: &Value, extra: Extra) -> Vec<String> {
    let mut items: Vec<String> = extra
        .table()
        .iter()
        .filter(|f| f.kind == Kind::Item)
        .flat_map(|f| fact_values(entity, f))
        .collect();
    items.sort();
    items.dedup();
    items
}
/// A card's facts of `extra` from `entity`, as name and value, in table order: items read as
/// their English label (`labels`, [`extra_items`]) and left out without one, each value its own
/// fact (an also-on source keeps several values of one name).
pub fn item_extra_facts(
    entity: &Value,
    labels: &BTreeMap<String, String>,
    extra: Extra,
) -> Vec<(&'static str, String)> {
    extra
        .table()
        .iter()
        .flat_map(|fact| {
            fact_values(entity, fact)
                .into_iter()
                .filter_map(move |v| match fact.kind {
                    Kind::Item => labels.get(&v).cloned(),
                    Kind::Date => Some(v),
                })
                .map(move |v| (fact.name, v))
        })
        .collect()
}
/// Every fact name an article's card may carry (`resolver::web::ATTRIBUTES` allows them).
pub const FACTS: &[&str] = &[
    "born",
    "died",
    "birthplace",
    "occupation",
    "started",
    "date",
    "country",
    "location",
    "organizer",
    "sport",
    "located_in",
    "founded",
    "headquarters",
    "published",
    "creator",
    "genre",
];
/// The facts of a card of `type_name`: by the first of person, event, place, organization and
/// creative work its type is; none for an `Article` or any other type.
/// The names of the facts that name items (read with their labels) on a card of `type_name`.
pub(crate) fn item_facts(type_name: &str) -> Vec<&'static str> {
    family(type_name)
        .iter()
        .filter(|f| matches!(f.kind, Kind::Item))
        .map(|f| f.name)
        .collect()
}
fn family(type_name: &str) -> &'static [ItemFact] {
    if type_name == "Article" {
        return &[];
    }
    let path = crate::model::type_path(type_name);
    let is = |t: &str| path.iter().any(|p| p == t);
    if is("Person") {
        PERSON
    } else if is("Event") {
        EVENT
    } else if is("Place") {
        PLACE
    } else if is("Organization") {
        ORGANIZATION
    } else if is("CreativeWork") {
        WORK
    } else {
        &[]
    }
}
/// The values a fact reads from `entity`: of its first property with a best-rank value that
/// reads, up to `max` distinct ones in statement order. An item value is the item's Q-id.
fn fact_values(entity: &Value, fact: &ItemFact) -> Vec<String> {
    for property in fact.properties {
        let mut values: Vec<String> = vec![];
        for snak in wikidata::best(&entity["claims"][*property]) {
            let value = &snak["datavalue"]["value"];
            let read = match fact.kind {
                Kind::Item => value["id"].as_str().and_then(hubs::qid),
                Kind::Date => date(value),
            };
            if let Some(read) = read.filter(|r| !values.contains(r)) {
                values.push(read);
            }
            if values.len() == fact.max {
                break;
            }
        }
        if !values.is_empty() {
            return values;
        }
    }
    vec![]
}
/// A Wikidata time value as a date: `1962` (a year), `1962-05` (a month), `1962-05-03` (a day),
/// by its precision. A date of the Julian calendar keeps its year only (its month and day are
/// not the Gregorian ones); a date before year 1 or less precise than a year reads as none.
fn date(v: &Value) -> Option<String> {
    let time = v["time"].as_str()?.strip_prefix('+')?;
    let precision = v["precision"].as_i64()?;
    let julian = v["calendarmodel"]
        .as_str()
        .is_some_and(|c| c.ends_with("/Q1985786"));
    let mut parts = time.split('T').next()?.splitn(3, '-');
    let year: u32 = parts.next()?.parse().ok().filter(|y| *y > 0)?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    match precision {
        9 => Some(year.to_string()),
        10 | 11 if julian => Some(year.to_string()),
        10 if (1..=12).contains(&month) => Some(format!("{year}-{month:02}")),
        11 if (1..=12).contains(&month) && (1..=31).contains(&day) => {
            Some(format!("{year}-{month:02}-{day:02}"))
        }
        _ => None,
    }
}
/// The items whose labels the card's facts name, for the type the item gives the card.
pub fn label_items(entity: &Value) -> Vec<String> {
    let Some(type_name) = item_type(entity) else {
        return vec![];
    };
    let mut items: Vec<String> = family(&type_name)
        .iter()
        .filter(|f| f.kind == Kind::Item)
        .flat_map(|f| fact_values(entity, f))
        .collect();
    items.sort();
    items.dedup();
    items
}
/// An article's card with what its item adds: the item's type ([`item_type`]; an `Article`
/// otherwise), its point (`P625`, on Earth), and the facts of the card's kind: a person's
/// `born`, `died` (dates), `birthplace` and `occupation`; an event's or event series' `started`
/// (its start, else when it was first held), `date`, `country`, `location`, `organizer` and
/// `sport`; a place's `country` and `located_in`; an organization's `founded`, `country` and
/// `headquarters`; a creative work's `published`, `creator` and `genre`. Items read as their
/// English label (`read.labels`), several values joined with "; "; an item without a label is
/// left out. The title, first paragraph and image stay the summary's.
pub fn apply_item(doc: &mut ResourceMeta, read: &ItemRead) {
    let entity = &read.entity;
    if let Some(type_name) = item_type(entity) {
        doc.set_type(&type_name);
    }
    if let Some(point) = crate::catalogue::wikidata::entity::point(entity) {
        doc.location = Some(point);
        doc.location_source = Some(crate::model::LocationSource::Page);
    }
    for fact in family(&doc.type_name) {
        let values: Vec<String> = fact_values(entity, fact)
            .into_iter()
            .filter_map(|v| match fact.kind {
                Kind::Item => read.labels.get(&v).cloned(),
                Kind::Date => Some(v),
            })
            .collect();
        if !values.is_empty() {
            doc.attributes
                .insert(fact.name.to_owned(), values.join("; "));
        }
    }
}
/// The facts an article's card states ([`apply_item`]), read from the stored card.
pub(crate) fn card_facts(doc: &ResourceMeta) -> Option<BTreeMap<String, String>> {
    if doc.source != "wikipedia" {
        return None;
    }
    let facts: BTreeMap<String, String> = doc
        .attributes
        .iter()
        .filter(|(k, v)| FACTS.contains(&k.as_str()) && !v.trim().is_empty())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    (!facts.is_empty()).then_some(facts)
}

/// One of Wikidata's other encyclopedias: the property, the service name, the URL of a value,
/// and which values are well formed (as the property's format says).
struct Encyclopedia {
    property: &'static str,
    site: &'static str,
    template: &'static str,
    valid: fn(&str) -> bool,
}
const ENCYCLOPEDIAS: &[Encyclopedia] = &[
    Encyclopedia {
        property: "P1417",
        site: "Britannica",
        template: "https://www.britannica.com/{}",
        valid: britannica,
    },
    Encyclopedia {
        property: "P3123",
        site: "Stanford Encyclopedia of Philosophy",
        template: "https://plato.stanford.edu/entries/{}/",
        valid: sep,
    },
    Encyclopedia {
        property: "P5088",
        site: "Internet Encyclopedia of Philosophy",
        template: "https://iep.utm.edu/{}/",
        valid: iep,
    },
    Encyclopedia {
        property: "P9526",
        site: "Scholarpedia",
        template: "http://www.scholarpedia.org/article/{}",
        valid: scholarpedia,
    },
    Encyclopedia {
        property: "P8885",
        site: "Namuwiki",
        template: "https://namu.wiki/w/{}",
        valid: namuwiki,
    },
];
pub(crate) fn britannica(v: &str) -> bool {
    let mut parts = v.split('/');
    matches!(
        parts.next(),
        Some(
            "topic"
                | "facts"
                | "place"
                | "event"
                | "science"
                | "technology"
                | "plant"
                | "animal"
                | "biography"
                | "sports"
                | "art"
                | "money"
        )
    ) && v.contains('/')
        && v.split('/').skip(1).all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_graphic() && b != b'?' && b != b'#')
        })
}
pub(crate) fn sep(v: &str) -> bool {
    !v.is_empty() && v.len() <= 128 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
pub(crate) fn iep(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.split('-')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase()))
}
pub(crate) fn scholarpedia(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 256
        && v.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}
pub(crate) fn namuwiki(v: &str) -> bool {
    !v.is_empty() && v.len() <= 512 && !v.chars().any(|c| c.is_control() || c == '#')
}
/// Language editions listed first when an article has more than the per-source cap.
pub(crate) const LANGUAGES: &[&str] = &[
    "en", "de", "fr", "es", "it", "ja", "ru", "pt", "zh", "pl", "nl", "ar", "sv", "uk", "fa", "ko",
    "tr", "id", "he", "cs", "vi", "fi", "no", "hu", "ca", "ro", "el", "da", "th", "bg", "sr", "hr",
];

/// The request that asks an article's own Wikipedia for its Wikidata item (`pageprops`,
/// redirects followed). Every reader builds it here, so they share its cached answer.
pub fn item_lookup(article: &Article) -> Result<Url, url::ParseError> {
    let mut url = Url::parse(&format!("https://{}.wikipedia.org/w/api.php", article.lang))?;
    url.query_pairs_mut()
        .append_pair("action", "query")
        .append_pair("prop", "pageprops")
        .append_pair("ppprop", "wikibase_item")
        .append_pair("titles", &article.title)
        .append_pair("redirects", "1")
        .append_pair("format", "json");
    Ok(url)
}

/// The Wikidata item of an article from its own Wikipedia (`pageprops`, redirects followed).
pub fn parse_item(v: &Value) -> Option<String> {
    v["query"]["pages"]
        .as_object()?
        .values()
        .find_map(|p| p["pageprops"]["wikibase_item"].as_str().and_then(hubs::qid))
}
/// What an article's own Wikipedia answered [`item_lookup`] with: the article's Wikidata item, or
/// `None` when that Wikipedia has no such article or the article has no item (a 404, or a page
/// without `wikibase_item`). Any other status, an API error sent with 200 and a body that is no
/// JSON are errors, so a read that failed is never taken for "no item" (the callers turn 429 and
/// 5xx into a retry first).
pub fn item_answer(status: u16, body: &[u8]) -> anyhow::Result<Option<String>> {
    match status {
        200 => {
            let v: Value = serde_json::from_slice(body)?;
            if let Some(code) = v["error"]["code"].as_str() {
                anyhow::bail!("wikipedia error: {code}");
            }
            Ok(parse_item(&v))
        }
        404 => Ok(None),
        status => anyhow::bail!("wikipedia answered {status}"),
    }
}
/// An item's keys and links, without `own` (the article itself).
pub fn found(item: &wikidata::Item, own: &Article) -> Found {
    let mut found = Found {
        keys: item_key(item),
        ..Default::default()
    };
    found.links = encyclopedias(item);
    found.links.extend(editions(item, Some(&own.lang)));
    found
}
/// What the `wikipedia` source records for an article: [`found`] with the item's own pages
/// ([`item_pages`]) after its encyclopedias, so the per-source cap cuts editions first.
pub fn article_found(item: &wikidata::Item, own: &Article) -> Found {
    let mut found = Found {
        keys: item_key(item),
        ..Default::default()
    };
    found.links = encyclopedias(item);
    found.links.extend(item_pages(item));
    found.links.extend(editions(item, Some(&own.lang)));
    found
}
/// An item's own page on Wikidata, keyed by the item (it is the item), and its one official
/// website ([`wikidata::Item::website`]), a link with no key: a website is not the item (a race's
/// site is its organizer's, shared by its other races), so it joins nothing.
pub fn item_pages(item: &wikidata::Item) -> Vec<Link> {
    let mut links = vec![];
    if let Some(qid) = hubs::qid(&item.qid) {
        links.push(named(
            item,
            Link::new(
                format!("https://www.wikidata.org/wiki/{qid}"),
                "Wikidata",
                "wikidata",
            ),
        ));
    }
    if let Some(site) = item.website() {
        links.push(Link::new(site, "Official website", "wikidata"));
    }
    links
}
/// An item's Q-id as a key.
pub(crate) fn item_key(item: &wikidata::Item) -> Vec<Key> {
    hubs::key::wikidata(&item.qid)
        .map(|key| Key {
            key,
            via: "wikidata".into(),
        })
        .into_iter()
        .collect()
}
/// A link an item's own claim or sitelink names: keyed by the item, so a tagged link that is it
/// joins the item's group.
pub(crate) fn named(item: &wikidata::Item, link: Link) -> Link {
    match hubs::key::wikidata(&item.qid) {
        Some(key) => link.keyed(key),
        None => link,
    }
}
/// An item's entries in the other encyclopedias, keyed by the item.
pub fn encyclopedias(item: &wikidata::Item) -> Vec<Link> {
    let mut links = vec![];
    for e in ENCYCLOPEDIAS {
        for value in item.id(e.property).iter().filter(|v| (e.valid)(v)).take(2) {
            let value = if e.property == "P8885" {
                percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC)
                    .to_string()
            } else {
                value.clone()
            };
            links.push(named(
                item,
                Link::new(e.template.replace("{}", &value), e.site, "wikidata"),
            ));
        }
    }
    links
}
/// An item's Wikipedia editions (its sitelinks), the major languages first, without `skip`,
/// keyed by the item.
pub fn editions(item: &wikidata::Item, skip: Option<&str>) -> Vec<Link> {
    let mut editions: Vec<Article> = item
        .sitelinks
        .values()
        .filter_map(|url| parse(url))
        .filter(|a| Some(a.lang.as_str()) != skip)
        .collect();
    let rank = |lang: &str| {
        LANGUAGES
            .iter()
            .position(|l| *l == lang)
            .unwrap_or(LANGUAGES.len())
    };
    editions.sort_by(|a, b| (rank(&a.lang), &a.lang).cmp(&(rank(&b.lang), &b.lang)));
    editions
        .into_iter()
        .map(|a| {
            named(
                item,
                Link::new(a.canonical, format!("Wikipedia ({})", a.lang), "wikidata"),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/tests/fixtures/hubs/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// A long article (Signal's page is over the page cap) gets its card from the summary.
    #[test]
    fn an_article_card_comes_from_its_summary() {
        let uri = "https://en.m.wikipedia.org/wiki/Signal_(software)";
        let article = parse(uri).unwrap();
        assert_eq!(
            summary_url(&article),
            "https://en.wikipedia.org/api/rest_v1/page/summary/Signal%5F%28software%29"
        );
        let doc = summary_card(uri, &article, &fixture("enwiki-summary-signal.json"), 3600)
            .unwrap()
            .bounded(crate::resolver::web::ATTRIBUTES)
            .unwrap();
        assert_eq!(
            (
                doc.type_name.as_str(),
                doc.name.as_deref(),
                doc.site.as_str()
            ),
            ("Article", Some("Signal (software)"), "Wikipedia (en)")
        );
        assert!(doc
            .description
            .as_deref()
            .is_some_and(|d| d.starts_with("Signal is an open-source, encrypted messaging")));
        assert!(doc
            .image
            .as_deref()
            .is_some_and(|i| i.starts_with("https://")));
        assert!(summary_card(uri, &article, &serde_json::json!({"title": " "}), 3600).is_none());
    }

    #[test]
    fn every_spelling_of_an_article_has_one_canonical_url() {
        for (uri, canonical) in [
            (
                "https://en.wikipedia.org/wiki/OK_Computer",
                "https://en.wikipedia.org/wiki/OK_Computer",
            ),
            (
                "https://en.m.wikipedia.org/wiki/OK_Computer#Release",
                "https://en.wikipedia.org/wiki/OK_Computer",
            ),
            (
                "https://en.wikipedia.org/wiki/OK%20Computer",
                "https://en.wikipedia.org/wiki/OK_Computer",
            ),
            (
                "https://en.wikipedia.org/w/index.php?title=OK_Computer&oldid=1234567",
                "https://en.wikipedia.org/wiki/OK_Computer",
            ),
            (
                "https://de.wikipedia.org/wiki/K%C3%B6ln",
                "https://de.wikipedia.org/wiki/K%C3%B6ln",
            ),
            (
                "https://de.wikipedia.org/wiki/Köln",
                "https://de.wikipedia.org/wiki/K%C3%B6ln",
            ),
            (
                "https://en.wikipedia.org/wiki/Who%3F_(album)",
                "https://en.wikipedia.org/wiki/Who%3F_(album)",
            ),
            (
                "https://zh-yue.wikipedia.org/wiki/X",
                "https://zh-yue.wikipedia.org/wiki/X",
            ),
        ] {
            let a = parse(uri).unwrap_or_else(|| panic!("{uri}"));
            assert_eq!(a.canonical, canonical, "{uri}");
            assert_eq!(parse(canonical).unwrap().canonical, canonical);
        }
        for uri in [
            "https://www.wikipedia.org/",
            "https://en.wikipedia.org/",
            "https://en.wikipedia.org/w/index.php?search=x",
            "https://en.wikipedia.org/wiki/",
            "https://en.wikipedia.org/wiki/A%7CB",
            "https://evil.wikipedia.org.example/wiki/X",
            "https://commons.wikimedia.org/wiki/X",
            // Titles MediaWiki refuses, which a URL reads otherwise.
            "https://en.wikipedia.org/wiki/%2E%2E",
            "https://en.wikipedia.org/wiki/.%2Fx",
            "https://en.wikipedia.org/wiki/a%2F..%2Fb",
            "https://en.wikipedia.org/w/index.php?title=../Main_Page",
            "https://en.wikipedia.org/wiki/100%2541",
        ] {
            assert!(parse(uri).is_none(), "{uri}");
        }
    }

    /// A `\` in a title is percent-encoded in its canonical link (a URL reads `\` as `/`), so
    /// the link reads back as the same article.
    #[test]
    fn a_backslash_in_a_title_reads_back() {
        for (uri, title, canonical) in [
            (
                "https://en.wikipedia.org/wiki/..%5C",
                "..\\",
                "https://en.wikipedia.org/wiki/..%5C",
            ),
            (
                "https://en.wikipedia.org/w/index.php?title=C:%5CWindows",
                "C:\\Windows",
                "https://en.wikipedia.org/wiki/C:%5CWindows",
            ),
        ] {
            let a = parse(uri).unwrap_or_else(|| panic!("{uri}"));
            assert_eq!((a.title.as_str(), a.canonical.as_str()), (title, canonical));
            assert_eq!(parse(canonical), Some(a));
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig { cases: 3000, ..Default::default() })]
        /// Property: an article's canonical link reads back as the same article, whatever its
        /// title, given as a path or as `index.php?title=`; a plain title (letters, digits, `\`,
        /// `.`, `/`, `?`, `%` with no escape after it) always names an article.
        #[test]
        fn a_canonical_link_reads_back_as_its_article(
            title in "[^#<>\\[\\]{}|\\x00-\\x1f\\x7f-\\x9f]{1,40}",
            plain in "[A-Za-z0-9][A-Za-z0-9\\\\.?/ _%-]{0,30}",
        ) {
            for title in [&title, &plain] {
                let encoded = percent_encoding::utf8_percent_encode(title, percent_encoding::NON_ALPHANUMERIC);
                for uri in [
                    format!("https://en.wikipedia.org/wiki/{encoded}"),
                    format!("https://de.m.wikipedia.org/w/index.php?title={encoded}"),
                ] {
                    if let Some(a) = parse(&uri) {
                        let again = parse(&a.canonical);
                        proptest::prop_assert_eq!(again.as_ref(), Some(&a), "{}", uri);
                    }
                }
            }
            let named_as = plain.trim().replace(' ', "_");
            let named = !relative(&named_as)
                && !named_as.as_bytes().windows(3).any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit());
            if named {
                let encoded = percent_encoding::utf8_percent_encode(&plain, percent_encoding::NON_ALPHANUMERIC);
                let uri = format!("https://en.wikipedia.org/wiki/{encoded}");
                proptest::prop_assert!(parse(&uri).is_some(), "{}", uri);
            }
        }
    }

    #[test]
    fn an_item_lists_other_editions_and_encyclopedias() {
        assert_eq!(
            parse_item(&fixture("enwiki-ok-computer.json")).as_deref(),
            Some("Q202996")
        );
        assert_eq!(
            parse_item(&fixture("enwiki-kant-redirect.json")).as_deref(),
            Some("Q9312")
        );
        assert_eq!(parse_item(&fixture("enwiki-missing.json")), None);
        let items = wikidata::parse_entities(&fixture("wd-kant.json"));
        let own = parse("https://en.wikipedia.org/wiki/Immanuel_Kant").unwrap();
        let found = found(&items[0], &own);
        assert_eq!(found.keys[0].key, "wikidata:Q9312");
        let links: Vec<(&str, &str)> = found
            .links
            .iter()
            .map(|l| (l.site.as_str(), l.uri.as_str()))
            .collect();
        for expected in [
            (
                "Britannica",
                "https://www.britannica.com/biography/Immanuel-Kant",
            ),
            (
                "Stanford Encyclopedia of Philosophy",
                "https://plato.stanford.edu/entries/kant/",
            ),
            (
                "Internet Encyclopedia of Philosophy",
                "https://iep.utm.edu/kantview/",
            ),
            (
                "Wikipedia (de)",
                "https://de.wikipedia.org/wiki/Immanuel_Kant",
            ),
        ] {
            assert!(links.contains(&expected), "{expected:?}");
        }
        // Never itself; the major languages first.
        assert!(links.iter().all(|(site, _)| *site != "Wikipedia (en)"));
        let editions: Vec<&str> = links
            .iter()
            .filter(|(s, _)| s.starts_with("Wikipedia"))
            .map(|(s, _)| *s)
            .collect();
        assert_eq!(
            &editions[..3],
            ["Wikipedia (de)", "Wikipedia (fr)", "Wikipedia (es)"]
        );
        // Wikiquote and Wikisource sitelinks are not Wikipedia editions.
        assert!(editions.len() > 100, "{}", editions.len());
    }

    /// The card of a recorded article with its recorded item and labels.
    fn card_of(summary: &str, item: &str, labels: &str) -> ResourceMeta {
        let v = fixture(summary);
        let title = v["titles"]["canonical"].as_str().unwrap();
        let uri = format!("https://en.wikipedia.org/wiki/{title}");
        let article = parse(&uri).unwrap();
        let mut doc = summary_card(&uri, &article, &v, 3600).unwrap();
        let qid = summary_item(&v).unwrap();
        let entity = fixture(item)["entities"][qid.as_str()].clone();
        let labels = wikidata::parse_labels(&fixture(labels));
        assert_eq!(
            label_items(&entity),
            labels.keys().cloned().collect::<Vec<_>>(),
            "{item}"
        );
        apply_item(
            &mut doc,
            &ItemRead {
                entity,
                labels,
                labels_read: true,
            },
        );
        doc.bounded(crate::resolver::web::ATTRIBUTES).unwrap()
    }
    /// A card's facts, by name.
    fn facts_of(doc: &ResourceMeta) -> Vec<(String, String)> {
        card_facts(doc).unwrap_or_default().into_iter().collect()
    }
    fn pairs(facts: &[(&str, &str)]) -> Vec<(String, String)> {
        facts
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// An article's card takes its item's type, point and facts: a recurring race is an event
    /// series with when it was first held, where and its sports; a person has their dates,
    /// birthplace and occupations; a race track (a class the table does not list, with a
    /// coordinate) is a place with its point, country and area. Title, text and image stay the
    /// summary's.
    #[test]
    fn an_article_card_takes_its_items_type_point_and_facts() {
        let race = card_of(
            "enwiki-summary-24-hours-of-daytona.json",
            "wd-daytona.json",
            "wd-labels-daytona.json",
        );
        assert_eq!(race.type_name, "EventSeries");
        assert_eq!(race.name.as_deref(), Some("24 Hours of Daytona"));
        assert_eq!(race.site, "Wikipedia (en)");
        assert!(race.location.is_none() && race.start.is_none());
        assert_eq!(
            facts_of(&race),
            pairs(&[
                ("country", "United States"),
                ("location", "Daytona International Speedway"),
                ("sport", "sports car racing; automobile endurance racing"),
                ("started", "1962"),
            ])
        );
        let kant = card_of(
            "enwiki-summary-immanuel-kant.json",
            "wd-kant.json",
            "wd-labels-kant.json",
        );
        assert_eq!(kant.type_name, "Person");
        assert_eq!(
            facts_of(&kant),
            pairs(&[
                ("birthplace", "Königsberg"),
                ("born", "1724-04-22"),
                ("died", "1804-02-12"),
                ("occupation", "philosopher; anthropologist; physicist"),
            ])
        );
        let track = card_of(
            "enwiki-summary-daytona-international-speedway.json",
            "wd-daytona-speedway.json",
            "wd-labels-daytona-speedway.json",
        );
        assert_eq!(track.type_name, "Place");
        let point = track.location.as_ref().unwrap();
        assert!((point.lat - 29.18).abs() < 0.01 && (point.lon + 81.07).abs() < 0.01);
        assert!(matches!(
            track.location_source,
            Some(crate::model::LocationSource::Page)
        ));
        assert_eq!(
            facts_of(&track),
            pairs(&[
                ("country", "United States"),
                ("located_in", "Daytona Beach")
            ])
        );
        // The language attribute is no fact.
        assert_eq!(track.attributes["language"], "en");
    }

    /// A reading that did not read the item (`unread_item`) keeps the type, point and facts the
    /// stored card took from it, and is read again less and less often; one whose labels alone
    /// failed keeps its own type and dates and takes the stored facts that name items. A stored
    /// card of another article gives nothing.
    #[test]
    fn a_reading_without_the_item_keeps_the_stored_cards() {
        let stored = card_of(
            "enwiki-summary-daytona-international-speedway.json",
            "wd-daytona-speedway.json",
            "wd-labels-daytona-speedway.json",
        );
        let v = fixture("enwiki-summary-daytona-international-speedway.json");
        let uri = "https://en.wikipedia.org/wiki/Daytona_International_Speedway";
        let summary = summary_card(uri, &parse(uri).unwrap(), &v, 3600).unwrap();
        let mut unread = summary.clone();
        unread.unread_item = true;
        let soon = chrono::Utc::now() + chrono::Duration::seconds(60);
        unread.refresh_by = Some(soon);
        let mut older = stored.clone();
        older.fetched_at -= 3 * 3600 * 1000;
        unread.keep_enriched(&older);
        assert_eq!(unread.type_name, "Place");
        assert_eq!(
            serde_json::to_value(&unread.location).unwrap(),
            serde_json::to_value(&stored.location).unwrap()
        );
        assert!(unread.location.is_some());
        assert_eq!(facts_of(&unread), facts_of(&stored));
        assert!(!unread.unread_item);
        // Twice as long as since the stored reading.
        assert!(unread.refresh_by.unwrap() >= soon + chrono::Duration::hours(5));

        let race = card_of(
            "enwiki-summary-24-hours-of-daytona.json",
            "wd-daytona.json",
            "wd-labels-daytona.json",
        );
        let mut labels_failed = race.clone();
        labels_failed
            .attributes
            .retain(|k, _| k != "country" && k != "sport");
        labels_failed
            .attributes
            .insert("started".into(), "1963".into());
        labels_failed.unread_item = true;
        labels_failed.keep_enriched(&race);
        assert_eq!(labels_failed.attributes["started"], "1963");
        assert_eq!(labels_failed.attributes["country"], "United States");
        assert_eq!(labels_failed.type_name, "EventSeries");
        // An item that now types the card another kind keeps its own type and no point of the
        // stored card's, and takes no fact of the stored card's kind.
        let mut retyped = race.clone();
        retyped
            .attributes
            .retain(|k, _| !FACTS.contains(&k.as_str()));
        retyped.set_type("Person");
        retyped.location = None;
        retyped.unread_item = true;
        retyped.keep_enriched(&stored);
        assert_eq!(retyped.type_name, "Person");
        assert!(retyped.location.is_none());
        assert_eq!(card_facts(&retyped), None);

        let mut other = summary;
        other.unread_item = true;
        other.keep_enriched(&race);
        assert_eq!(other.type_name, "Article");
        assert_eq!(card_facts(&other), None);
    }

    /// An item with no class in the table and no point leaves the `Article` with no facts; so
    /// does a card of another source with the same attributes.
    #[test]
    fn an_item_that_says_nothing_leaves_an_article() {
        let v = fixture("enwiki-summary-signal.json");
        let uri = "https://en.wikipedia.org/wiki/Signal_(software)";
        let mut doc = summary_card(uri, &parse(uri).unwrap(), &v, 3600).unwrap();
        let entity = serde_json::json!({"id": "Q1", "type": "item", "claims": {
            "P31": [{"rank": "normal", "mainsnak": {"datavalue": {"value": {"id": "Q341"}}}}],
            "P571": [{"rank": "normal", "mainsnak": {"datavalue": {"value": {
                "time": "+2014-07-29T00:00:00Z", "precision": 11}}}}],
        }});
        assert_eq!(item_type(&entity), None);
        assert!(label_items(&entity).is_empty());
        apply_item(
            &mut doc,
            &ItemRead {
                entity,
                ..Default::default()
            },
        );
        assert_eq!(doc.type_name, "Article");
        assert_eq!(card_facts(&doc), None);
        doc.attributes.insert("born".into(), "1900".into());
        assert!(card_facts(&doc).is_some());
        doc.source = "web".into();
        assert_eq!(card_facts(&doc), None);
    }

    /// Dates read by their precision; a Julian date keeps its year, a date before year 1 or
    /// less precise than a year reads as none.
    #[test]
    fn a_date_reads_by_its_precision() {
        let d = |time: &str, precision: i64, calendar: &str| {
            date(&serde_json::json!({"time": time, "precision": precision,
                "calendarmodel": format!("http://www.wikidata.org/entity/{calendar}")}))
        };
        let gregorian = "Q1985727";
        assert_eq!(
            d("+1962-00-00T00:00:00Z", 9, gregorian).as_deref(),
            Some("1962")
        );
        assert_eq!(
            d("+1962-02-00T00:00:00Z", 10, gregorian).as_deref(),
            Some("1962-02")
        );
        assert_eq!(
            d("+1962-02-03T00:00:00Z", 11, gregorian).as_deref(),
            Some("1962-02-03")
        );
        assert_eq!(
            d("+0476-09-04T00:00:00Z", 11, "Q1985786").as_deref(),
            Some("476")
        );
        assert_eq!(d("-0500-00-00T00:00:00Z", 9, gregorian), None);
        assert_eq!(d("+1900-00-00T00:00:00Z", 8, gregorian), None);
        assert_eq!(d("+1962-00-00T00:00:00Z", 11, gregorian), None);
        assert_eq!(d("1962-01-01T00:00:00Z", 11, gregorian), None);
    }

    /// The `wikipedia` source lists the item's Wikidata page, keyed by the item, and its one
    /// official website at its best rank, with no key, after the encyclopedias and before the
    /// editions. A deprecated website gives way to the preferred one; two at the best rank give
    /// none.
    #[test]
    fn an_article_lists_its_wikidata_page_and_official_website() {
        let item = &wikidata::parse_entities(&fixture("wd-daytona.json"))[0];
        let own = parse("https://en.wikipedia.org/wiki/24_Hours_of_Daytona").unwrap();
        let found = article_found(item, &own);
        assert_eq!(found.keys[0].key, "wikidata:Q216330");
        let links: Vec<(&str, &str, Option<&str>)> = found
            .links
            .iter()
            .map(|l| (l.site.as_str(), l.uri.as_str(), l.key.as_deref()))
            .collect();
        let wikidata_at = links.iter().position(|l| l.0 == "Wikidata").unwrap();
        assert_eq!(
            links[wikidata_at..wikidata_at + 2],
            [
                (
                    "Wikidata",
                    "https://www.wikidata.org/wiki/Q216330",
                    Some("wikidata:Q216330")
                ),
                (
                    "Official website",
                    "https://www.imsa.com/weathertech/",
                    None
                ),
            ]
        );
        assert!(links[..wikidata_at]
            .iter()
            .all(|l| !l.0.starts_with("Wikipedia")));
        assert!(links[wikidata_at + 2..]
            .iter()
            .all(|l| l.0.starts_with("Wikipedia (")));
        assert!(links.iter().all(|l| l.0 != "Wikipedia (en)"));
        // `found` (what the place sources list beside their own pages) is unchanged.
        assert!(found_has_no_pages(&self::found(item, &own)));
        let mut two = item.clone();
        two.websites = vec![
            "https://a.example.com/".into(),
            "https://b.example.com/".into(),
        ];
        assert_eq!(two.website(), None);
        two.websites = vec![
            "ftp://a.example.com/".into(),
            "https://b.example.com".into(),
        ];
        assert_eq!(two.website().as_deref(), Some("https://b.example.com/"));
    }
    fn found_has_no_pages(found: &Found) -> bool {
        found
            .links
            .iter()
            .all(|l| l.site != "Wikidata" && l.site != "Official website")
    }

    #[test]
    fn encyclopedia_ids_must_be_well_formed() {
        assert!(britannica("biography/Immanuel-Kant"));
        assert!(!britannica("biography"));
        assert!(!britannica("people/x"));
        assert!(sep("kant") && !sep("a b"));
        assert!(iep("kant-ethics") && !iep("Kant"));
        assert!(scholarpedia("Neural_networks") && !scholarpedia("a/b"));
    }
}
