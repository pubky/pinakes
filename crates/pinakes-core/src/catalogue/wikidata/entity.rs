//! One Wikidata entity (a line of the JSON dump, or an entity of a `wbgetentities` answer) as a
//! catalogue card.
//!
//! - **Kept:** items with an article in a Wikipedia edition ([`wikipedia_articles`]: a template, a
//!   category, a help page or another page outside the edition's articles is none) and none of
//!   Wikimedia's own classes ([`WIKIMEDIA_PAGES`]: categories, disambiguation pages, templates,
//!   lists, …) as a direct `P31`.
//! - **Link:** the English article, else the article of the first edition in
//!   `wikipedia::LANGUAGES` the item has, else the edition whose site name sorts first.
//! - **Keys:** `wikidata:Q…`; each identifier property with exactly one best-rank valid value
//!   (MusicBrainz at the item's own level, OpenStreetMap, IMDb, ISBN, DOI); a `url:` key for each
//!   Wikipedia article and each page of a service the item's identifiers name as the item itself
//!   (maps, stores, film, book and music services), with the keys those pages name.
//! - **Related:** the official websites (P856), and the item's one source code repository on
//!   GitHub or GitLab (P1324), also kept as its `repo:` key, which relates a shared link of the
//!   repository in the spellings the key folds ([`crate::catalogue::join`]) and never backs it.
//! - **Type** from the direct `P31` ([`TYPES`], [`ENSEMBLES`]), else music by its identifiers (an
//!   artist's only without a class or with a record label), else `Place` with an Earth coordinate, else `Thing`;
//!   **fame** from the number of Wikipedia editions.
//! - **Labels:** the items its genres (P136) and classes (P31) name, resolved to their English
//!   labels through [`Labels`].
//! - **Ids** ([`ids`]): every best-rank value of each identifier (datatype `external-id`) and
//!   link (datatype `url`) property, by property, and every sitelink's title by its site, kept as
//!   data.
use crate::catalogue::Card;
use crate::hubs::wikidata as hub;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

/// The longest entity line read (bytes). The largest items of the dump are a few megabytes
/// (Germany's, Q183, 2.3 MB).
pub const LINE_CAP: usize = 32 << 20;
/// Lines longer than this are parsed one at a time in the process: a parsed line takes many
/// times its bytes, so parsers never hold several large ones at once.
const LARGE_LINE: usize = 1 << 20;
/// The most Wikipedia articles whose links a card keys (the big editions first): a well-known
/// item has an article in a hundred editions or more, and every key costs index space; a link to a
/// smaller edition's article is fetched as any shared link is.
pub const ARTICLE_KEYS: usize = 16;
/// The most official websites a card relates.
const RELATED_SITES: usize = 3;
/// The most labels one card takes from its genres and classes, and the most values read per
/// property.
const LABEL_ITEMS: usize = 16;
/// Fame is the number of Wikipedia editions on a log scale: an item in 300 or more is 1.
const FAME_EDITIONS: usize = 300;
/// The other names a card keeps from the item's aliases and labels in other languages.
const OTHER_NAMES: usize = 15;
/// Languages a name and other names come from, in this order (then any other).
const NAME_LANGUAGES: [&str; 11] = [
    "en", "mul", "de", "fr", "es", "it", "nl", "pt", "ru", "ja", "zh",
];
/// Languages a description comes from, in this order.
const DESCRIPTION_LANGUAGES: [&str; 5] = ["en", "mul", "de", "fr", "es"];

/// Wikimedia's own classes: an item that is an instance of one is a page of the wikis (a
/// category, a disambiguation page, a template, a list, a project page, …), not a thing.
pub const WIKIMEDIA_PAGES: [&str; 20] = [
    "Q4167836",  // Wikimedia category
    "Q4167410",  // Wikimedia disambiguation page
    "Q11266439", // Wikimedia template
    "Q13406463", // Wikimedia list article
    "Q115595777",
    "Q22808320", // Wikimedia human name disambiguation page
    "Q11753321", // Wikimedia navigational template
    "Q23894233",
    "Q14204246", // Wikimedia project page
    "Q15184295", // Wikimedia module
    "Q17362920", // Wikimedia duplicated page
    "Q20010800",
    "Q59541917",
    "Q30432511",
    "Q15647814", // Wikimedia administration category
    "Q24046192",
    "Q56428020",
    "Q21528878", // Wikimedia redirect page
    "Q17633526", // Wikinews article
    "Q15407973", // Wikimedia disambiguation category (`music_enrichment::NOT_AN_ENTITY`)
];
/// Classes of genre items: the label of an item that is one of these is collected for the cards
/// that name it as a genre.
pub const GENRE_CLASSES: [&str; 7] = [
    "Q483394",   // genre
    "Q188451",   // music genre
    "Q201658",   // film genre
    "Q223393",   // literary genre
    "Q659563",   // video game genre
    "Q15961987", // television genre
    "Q1792379",  // art genre
];
/// Classes that make no label: the type already says it.
const NO_LABEL: [&str; 1] = ["Q5"];

/// The schema.org type of an item by its direct class (`P31`); the first class of the item in
/// this table wins. Every type is one `model::type_path` knows (tested).
pub const TYPES: &[(&str, &str)] = &[
    ("Q5", "Person"),
    ("Q11424", "Movie"),
    ("Q24869", "Movie"),
    ("Q202866", "Movie"),
    ("Q506240", "Movie"),
    ("Q93204", "Movie"),
    ("Q29168811", "Movie"),
    ("Q24862", "Movie"),
    ("Q17517379", "Movie"),
    ("Q226730", "Movie"),
    ("Q5398426", "TVSeries"),
    ("Q581714", "TVSeries"),
    ("Q63952888", "TVSeries"),
    ("Q1259759", "TVSeries"),
    ("Q117467246", "TVSeries"),
    ("Q15416", "TVSeries"),
    ("Q526877", "TVSeries"),
    ("Q3464665", "TVSeason"),
    ("Q21191270", "TVEpisode"),
    ("Q1983062", "TVEpisode"),
    ("Q1261214", "TVEpisode"),
    ("Q482994", "MusicAlbum"),
    ("Q208569", "MusicAlbum"),
    ("Q209939", "MusicAlbum"),
    ("Q222910", "MusicAlbum"),
    ("Q169930", "MusicAlbum"),
    ("Q134556", "MusicRecording"),
    ("Q7366", "MusicRecording"),
    ("Q105543609", "MusicComposition"),
    ("Q207628", "MusicComposition"),
    ("Q215380", "MusicGroup"),
    ("Q5741069", "MusicGroup"),
    ("Q2088357", "MusicGroup"),
    ("Q571", "Book"),
    ("Q7725634", "Book"),
    ("Q47461344", "Book"),
    ("Q8261", "Book"),
    ("Q1667921", "BookSeries"),
    ("Q7889", "VideoGame"),
    ("Q11410", "Game"),
    ("Q131436", "Game"),
    ("Q16521", "Taxon"),
    ("Q13442814", "ScholarlyArticle"),
    ("Q4830453", "Organization"),
    ("Q43229", "Organization"),
    ("Q6881511", "Organization"),
    ("Q163740", "Organization"),
    ("Q7278", "Organization"),
    ("Q783794", "Corporation"),
    ("Q891723", "Corporation"),
    ("Q327333", "GovernmentOrganization"),
    ("Q4438121", "SportsOrganization"),
    ("Q476028", "SportsTeam"),
    ("Q12973014", "SportsTeam"),
    ("Q3918", "CollegeOrUniversity"),
    ("Q875538", "CollegeOrUniversity"),
    ("Q3914", "School"),
    ("Q159334", "School"),
    ("Q9842", "School"),
    ("Q11032", "Newspaper"),
    ("Q1110794", "Newspaper"),
    ("Q1002697", "Periodical"),
    ("Q5633421", "Periodical"),
    ("Q35127", "WebSite"),
    ("Q7397", "SoftwareApplication"),
    ("Q166142", "SoftwareApplication"),
    ("Q9143", "ComputerLanguage"),
    ("Q34770", "Language"),
    ("Q1288568", "Language"),
    ("Q12136", "MedicalCondition"),
    ("Q12140", "Drug"),
    ("Q11173", "ChemicalSubstance"),
    ("Q7187", "Gene"),
    ("Q8054", "Protein"),
    ("Q431289", "Brand"),
    ("Q12737077", "Occupation"),
    ("Q28640", "Occupation"),
    ("Q2424752", "Product"),
    ("Q3305213", "Painting"),
    ("Q860861", "Sculpture"),
    ("Q24634210", "PodcastSeries"),
    ("Q1656682", "Event"),
    ("Q178561", "Event"),
    ("Q40231", "Event"),
    // A recurring event (a race, a festival, a conference held each year) is a series of events.
    ("Q15275719", "EventSeries"),
    ("Q18608583", "EventSeries"),
    ("Q27020041", "SportsEvent"),
    ("Q13406554", "SportsEvent"),
    ("Q132241", "Festival"),
    ("Q6256", "Country"),
    ("Q3624078", "Country"),
    ("Q35657", "State"),
    ("Q107390", "State"),
    ("Q515", "City"),
    ("Q1549591", "City"),
    ("Q5119", "City"),
    ("Q3957", "City"),
    ("Q532", "City"),
    ("Q486972", "City"),
    ("Q1093829", "City"),
    ("Q15284", "AdministrativeArea"),
    ("Q747074", "AdministrativeArea"),
    ("Q484170", "AdministrativeArea"),
    ("Q262166", "AdministrativeArea"),
    ("Q70208", "AdministrativeArea"),
    ("Q3184121", "AdministrativeArea"),
    ("Q2039348", "AdministrativeArea"),
    ("Q8502", "Mountain"),
    ("Q54050", "Mountain"),
    ("Q8072", "Volcano"),
    ("Q4022", "RiverBodyOfWater"),
    ("Q23397", "LakeBodyOfWater"),
    ("Q165", "SeaBodyOfWater"),
    ("Q9430", "OceanBodyOfWater"),
    ("Q23442", "Landform"),
    ("Q33506", "Museum"),
    ("Q207694", "Museum"),
    ("Q16970", "Church"),
    ("Q2977", "Church"),
    ("Q32815", "Mosque"),
    ("Q34627", "Synagogue"),
    ("Q44613", "PlaceOfWorship"),
    ("Q44539", "PlaceOfWorship"),
    ("Q23413", "LandmarksOrHistoricalBuildings"),
    ("Q16560", "LandmarksOrHistoricalBuildings"),
    ("Q4989906", "LandmarksOrHistoricalBuildings"),
    ("Q1248784", "Airport"),
    ("Q55488", "TrainStation"),
    ("Q483110", "StadiumOrArena"),
    ("Q22698", "Park"),
    ("Q46169", "Park"),
    ("Q12280", "Bridge"),
    ("Q39614", "Cemetery"),
    ("Q16917", "Hospital"),
    ("Q7075", "Library"),
    ("Q27686", "Hotel"),
    ("Q11707", "Restaurant"),
    ("Q43501", "Zoo"),
    ("Q40080", "Beach"),
];

/// The kinds of musical ensemble (bands, duos, orchestras, choirs, ...): the classes under
/// "musical ensemble" (Q2088357, by `P279`) with at least ten items that have an article, read
/// from Wikidata in December 2026, but for the three in [`TYPES`]. Each is a `MusicGroup`.
const ENSEMBLES: [&str; 99] = [
    "Q9212979",   // musical duo
    "Q131186",    // choir
    "Q42998",     // orchestra
    "Q641066",    // girl group
    "Q11446438",  // female idol group
    "Q239582",    // symphony orchestra
    "Q216337",    // boy band
    "Q207338",    // string quartet
    "Q1426710",   // marching band
    "Q281643",    // musical trio
    "Q20819922",  // opera company
    "Q120544",    // vocal group
    "Q2470540",   // chamber orchestra
    "Q3276909",   // mixed choir
    "Q762048",    // concert band
    "Q56816954",  // heavy metal band
    "Q25391823",  // punk band
    "Q19464263",  // rap group
    "Q1684352",   // male choir
    "Q11664239",  // music unit
    "Q1078286",   // military band
    "Q2707384",   // side project
    "Q881942",    // wind orchestra
    "Q19351429",  // a cappella group
    "Q1135557",   // quartet
    "Q215048",    // supergroup
    "Q8059337",   // youth orchestra
    "Q7558495",   // solo musical project
    "Q108424578", // idol group
    "Q11264216",  // fanfare orchestra
    "Q3244156",   // brass band
    "Q2491498",   // pop band
    "Q207378",    // big band
    "Q1261230",   // drum and bugle corps
    "Q6619719",   // fictional musical ensemble
    "Q3085519",   // pipe band
    "Q1684430",   // jazz band
    "Q6942541",   // musical collective
    "Q113292621", // folk music group
    "Q1723154",   // chamber choir
    "Q10269077",  // sertanejo duo
    "Q1775755",   // school band
    "Q1776834",   // boys' choir
    "Q11578153",  // male idol group
    "Q1451652",   // female choir
    "Q12302",     // bagad
    "Q389888",    // quintet
    "Q7623897",   // all-female band
    "Q18444336",  // unit group
    "Q1753063",   // children's choir
    "Q1711403",   // youth symphony orchestra
    "Q2989770",   // cobla
    "Q136450043", // ad hoc orchestra
    "Q850978",    // seiyū vocalist group
    "Q43304311",  // piano trio
    "Q21998289",  // sinfonietta
    "Q12360944",  // singing duo
    "Q3736859",   // virtual band
    "Q7229089",   // pop duo
    "Q61653556",  // gay men's chorus
    "Q48805843",  // police band
    "Q78425721",  // musical family
    "Q1538570",   // gospel choir
    "Q591250",    // youth choir
    "Q11284860",  // amateur orchestra
    "Q19191604",  // chamber music ensemble
    "Q80003726",  // military music unit
    "Q1090674",   // string orchestra
    "Q12376778",  // vocal trio
    "Q1398645",   // vocal quartet
    "Q120145795", // United States army band unit
    "Q19464251",  // hip-hop collective
    "Q20715189",  // barbershop quartet
    "Q29881373",  // vocal ensemble
    "Q12765911",  // folkloristic group
    "Q290702",    // music chapel
    "Q1190668",   // tribute band
    "Q12765907",  // folk ensemble
    "Q1164847",   // dansband
    "Q109429068", // guitar duo
    "Q2382616",   // dweilorkest
    "Q1820625",   // LGBT chorus
    "Q883323",    // brass ensemble
    "Q71129815",  // electronica duo
    "Q19201596",  // symphonic radio orchestra
    "Q814344",    // backing band
    "Q43136500",  // piano duo
    "Q5154918",   // community band
    "Q1340826",   // regional youth choir
    "Q1069564",   // wind quintet
    "Q106821425", // Love Live! music group
    "Q4863056",   // Baroque orchestra
    "Q140010193", // sibling musical trio
    "Q11072804",  // instrumental ensemble
    "Q120146527", // United States navy band unit
    "Q432536",    // brass quintet
    "Q1261571",   // radio orchestra
    "Q1944586",   // sextet
    "Q9390516",   // chamber ensemble
];

/// The site names of wikis that are not a Wikipedia edition though their name ends in `wiki`.
const NOT_WIKIPEDIA: [&str; 17] = [
    "commonswiki",
    "specieswiki",
    "metawiki",
    "mediawikiwiki",
    "wikidatawiki",
    "sourceswiki",
    "outreachwiki",
    "wikimaniawiki",
    "incubatorwiki",
    "foundationwiki",
    "wikifunctionswiki",
    "abstractwiki",
    "testwiki",
    "testwikidatawiki",
    "strategywiki",
    "officewiki",
    "betawikiversitywiki",
];

/// A Wikipedia article an item has: the edition's language code, as its host names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Article {
    pub site: String,
    pub lang: String,
    /// The canonical link (`wikipedia::parse`).
    pub uri: String,
}

/// The edition a sitelink's site name (`enwiki`, `zh_yuewiki`) is, if it is a Wikipedia.
pub fn wikipedia_lang(site: &str) -> Option<String> {
    if NOT_WIKIPEDIA.contains(&site) {
        return None;
    }
    let code = site.strip_suffix("wiki")?;
    if !(2..=16).contains(&code.len())
        || !code.starts_with(|c: char| c.is_ascii_lowercase())
        || !code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        || code.split('_').any(|part| part.is_empty())
    {
        return None;
    }
    // The one edition whose host is not its site name with `-` for `_`.
    Some(match code {
        "be_x_old" => "be-tarask".to_owned(),
        code => code.replace('_', "-"),
    })
}

/// A namespace's name as MediaWiki compares them: `_` is a space, letter case is none.
fn folded(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| c == '_' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .collect();
    words.join(" ").to_lowercase()
}
/// The namespaces of a Wikipedia edition that hold no articles (templates, categories, modules,
/// project and help pages, MediaWiki's settings, portals, ...), by the names a title starts with
/// there: the edition's own and those every MediaWiki knows. From
/// `data/wikipedia-namespaces.json`, which is what each edition says of itself: a namespace it
/// calls content (Spanish `Anexo`) is not among them.
fn internal_namespaces() -> &'static (BTreeSet<String>, HashMap<String, BTreeSet<String>>) {
    static NAMES: std::sync::OnceLock<(BTreeSet<String>, HashMap<String, BTreeSet<String>>)> =
        std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        #[derive(serde::Deserialize)]
        struct File {
            every: Vec<String>,
            editions: HashMap<String, Vec<String>>,
        }
        let file: File = serde_json::from_str(include_str!(
            "../../../../../data/wikipedia-namespaces.json"
        ))
        .expect("data/wikipedia-namespaces.json parses");
        let set = |names: Vec<String>| names.iter().map(|n| folded(n)).collect();
        let editions = file.editions.into_iter();
        (
            set(file.every),
            editions.map(|(site, names)| (site, set(names))).collect(),
        )
    })
}
/// Whether a title is a page outside a Wikipedia edition's articles: MediaWiki reads what stands
/// before the first `:` as a namespace whenever the edition has one of that name, so no article
/// can be titled so (`2001: A Space Odyssey` is one: no edition has a namespace `2001`).
fn internal_page(site: &str, title: &str) -> bool {
    let Some((namespace, _)) = title.split_once(':') else {
        return false;
    };
    let namespace = folded(namespace);
    let (every, editions) = internal_namespaces();
    every.contains(&namespace) || editions.get(site).is_some_and(|e| e.contains(&namespace))
}

/// The item's Wikipedia articles, in the order cards rank editions: English, then
/// `wikipedia::LANGUAGES`, then by site name.
pub fn wikipedia_articles(entity: &Value) -> Vec<Article> {
    wikipedia_pages(entity).0
}
/// The item's Wikipedia articles ([`wikipedia_articles`]), and how many pages it has in Wikipedia
/// editions outside their articles ([`internal_page`]). An item with more of those than articles
/// is about such a page, so its titles with a `:` count as one too: an edition without that
/// namespace has the page among its articles, under the same kind of name (Luxembourgish
/// `Portal:Belsch`).
fn wikipedia_pages(entity: &Value) -> (Vec<Article>, usize) {
    let titles: Vec<(&String, &str)> = entity["sitelinks"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(site, _)| wikipedia_lang(site).is_some())
        .filter_map(|(site, link)| Some((site, link["title"].as_str()?)))
        .collect();
    let (internal, mut titles): (Vec<_>, Vec<_>) = titles
        .into_iter()
        .partition(|(site, title)| internal_page(site, title));
    if internal.len() > titles.len() {
        titles.retain(|(_, title)| !title.contains(':'));
    }
    let mut articles: Vec<Article> = titles
        .into_iter()
        .filter_map(|(site, title)| {
            let lang = wikipedia_lang(site)?;
            if title.is_empty() || title.len() > 512 {
                return None;
            }
            let encoded = percent_encoding::utf8_percent_encode(
                &title.replace(' ', "_"),
                percent_encoding::NON_ALPHANUMERIC,
            )
            .to_string();
            let article =
                crate::wikipedia::parse(&format!("https://{lang}.wikipedia.org/wiki/{encoded}"))?;
            // Only a link that reads back as itself: a title whose canonical form a URL parser
            // reads otherwise (`..\`, where `\` is `/` in a URL) keys nothing it could be shared as.
            crate::wikipedia::parse(&article.canonical)
                .filter(|again| again.canonical == article.canonical)?;
            Some(Article {
                site: site.clone(),
                lang,
                uri: article.canonical,
            })
        })
        .collect();
    let rank = |a: &Article| {
        crate::wikipedia::LANGUAGES
            .iter()
            .position(|l| *l == a.lang)
            .unwrap_or(crate::wikipedia::LANGUAGES.len())
    };
    articles.sort_by(|a, b| (rank(a), &a.site).cmp(&(rank(b), &b.site)));
    (articles, internal.len())
}

/// The best-rank values of a property, at most `cap`: the values of `hubs::wikidata::best`'s
/// main snaks (preferred if any statement is, else normal, a statement without a rank counting
/// as normal; never deprecated; no "no value" or "unknown value").
fn best<'a>(entity: &'a Value, property: &str, cap: usize) -> Vec<&'a Value> {
    crate::hubs::wikidata::best(&entity["claims"][property])
        .into_iter()
        .map(|s| &s["datavalue"]["value"])
        .take(cap)
        .collect()
}
/// The items a property names at its best rank, in order, each once.
fn best_items(entity: &Value, property: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    best(entity, property, LABEL_ITEMS * 4)
        .into_iter()
        .filter_map(|v| hub_qid(v["id"].as_str()?))
        .filter(|q| seen.insert(q.clone()))
        .collect()
}
fn hub_qid(s: &str) -> Option<String> {
    crate::hubs::qid(s)
}
/// The one valid best-rank text value of a property (`hubs::wikidata::single`), as `valid`
/// spells it: none when there are none or several different ones.
fn one_text(
    entity: &Value,
    property: &str,
    valid: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    crate::hubs::wikidata::single(
        best(entity, property, 64)
            .into_iter()
            .filter_map(|v| valid(v.as_str()?)),
        |_| true,
    )
}
/// A positive decimal number without leading zeros, at most 20 digits.
fn digits(v: &str) -> Option<String> {
    (!v.is_empty() && v.len() <= 20 && !v.starts_with('0') && v.bytes().all(|b| b.is_ascii_digit()))
        .then(|| v.to_owned())
}

/// A text value of a language map (`labels`, `descriptions`) in the first of `langs` it has.
fn text_in<'a>(map: &'a Value, langs: &[&str]) -> Option<&'a str> {
    langs
        .iter()
        .find_map(|l| map[*l]["value"].as_str().filter(|v| !v.trim().is_empty()))
}

/// What one entity line gives.
#[derive(Debug, Default)]
pub struct Parsed {
    /// The card, when the entity is a kept item.
    pub card: Option<Card>,
    /// The items its labels come from, in order (genres, then classes).
    pub label_items: Vec<u32>,
    /// The entity's own label, when it is a class or a genre others may name: `None` inside is
    /// an item whose label makes no tag label.
    pub label: Option<(u32, Option<Box<str>>)>,
    /// The Wikipedia editions with an article on a kept item, at most [`FAME_EDITIONS`]: how known
    /// it is, in the order of its card's fame.
    pub editions: usize,
    /// What kind of line it was.
    pub kind: Kind,
}
/// What kind of entity line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    /// An item kept as a card.
    Kept,
    /// An item with no Wikipedia article (or no line worth parsing).
    #[default]
    NoArticle,
    /// An item that is one of Wikimedia's own pages: by its class, or with no page in a Wikipedia
    /// edition but ones outside its articles.
    WikimediaPage,
    /// An item with an article but no card (no name, a link Pinakes can't use).
    Unusable,
    /// Not an item (a property, a lexeme) or not one entity (`[`, `]`).
    Other,
    /// Not JSON, or larger than [`LINE_CAP`].
    Bad,
}

/// The number of a Q-id (`Q42` -> 42).
pub fn qid_number(qid: &str) -> Option<u32> {
    let digits = qid.strip_prefix('Q')?;
    if digits.is_empty() || digits.len() > 10 || digits.starts_with('0') {
        return None;
    }
    digits.parse().ok()
}

/// Labels of items, as tag labels; an item mapped to `None` has none (its label is too long, or
/// it has no English one).
pub type Labels = HashMap<u32, Option<Box<str>>>;

/// Whether a dump line can be skipped without parsing: it names no site (so has no sitelink),
/// is not a subclass, and names no genre class. A line it can't rule out is parsed.
pub fn worth_parsing(line: &[u8]) -> bool {
    use memchr::memmem::Finder;
    static FINDERS: std::sync::LazyLock<Vec<Finder<'static>>> = std::sync::LazyLock::new(|| {
        ["\"site\"".to_owned(), "\"P279\"".to_owned()]
            .into_iter()
            .chain(GENRE_CLASSES.iter().map(|q| format!("\"{q}\"")))
            .map(|needle| Finder::new(needle.as_bytes()).into_owned())
            .collect()
    });
    FINDERS.iter().any(|f| f.find(line).is_some())
}

/// One dump line (with or without its trailing comma) as what it gives; `labels` resolves the
/// labels known so far.
pub fn parse_line(line: &[u8], labels: &Labels) -> Parsed {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line = line.strip_suffix(b",").unwrap_or(line);
    let trimmed = line.trim_ascii();
    if trimmed.is_empty() || trimmed == b"[" || trimmed == b"]" {
        return Parsed {
            kind: Kind::Other,
            ..Parsed::default()
        };
    }
    if trimmed.len() > LINE_CAP {
        return Parsed {
            kind: Kind::Bad,
            ..Parsed::default()
        };
    }
    if !worth_parsing(trimmed) {
        return Parsed::default();
    }
    static LARGE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time =
        (trimmed.len() > LARGE_LINE).then(|| LARGE.lock().unwrap_or_else(|e| e.into_inner()));
    match serde_json::from_slice::<Value>(trimmed) {
        Ok(entity) => parse_entity(entity, labels),
        Err(_) => Parsed {
            kind: Kind::Bad,
            ..Parsed::default()
        },
    }
}

/// One entity as what it gives.
pub fn parse_entity(entity: Value, labels: &Labels) -> Parsed {
    let mut parsed = Parsed::default();
    if entity["type"] != "item" {
        parsed.kind = Kind::Other;
        return parsed;
    }
    let Some(qid) = entity["id"].as_str().and_then(hub_qid) else {
        parsed.kind = Kind::Other;
        return parsed;
    };
    let Some(number) = qid_number(&qid) else {
        parsed.kind = Kind::Other;
        return parsed;
    };
    let classes = best_items(&entity, "P31");
    // A class or a genre: its label is kept for the cards that name it.
    let genre = classes.iter().any(|c| GENRE_CLASSES.contains(&c.as_str()));
    if genre || !best(&entity, "P279", 1).is_empty() {
        let label = text_in(&entity["labels"], &["en", "mul"])
            .and_then(crate::catalogue::label)
            .map(String::into_boxed_str);
        parsed.label = Some((number, label));
    }
    let (articles, internal) = wikipedia_pages(&entity);
    if articles.is_empty() {
        parsed.kind = match internal {
            0 => Kind::NoArticle,
            _ => Kind::WikimediaPage,
        };
        return parsed;
    }
    if classes
        .iter()
        .any(|c| WIKIMEDIA_PAGES.contains(&c.as_str()))
    {
        parsed.kind = Kind::WikimediaPage;
        return parsed;
    }
    match card(entity, &qid, &classes, &articles) {
        Some((card, label_items)) => {
            parsed.card = Some(resolve(card, &label_items, labels).0);
            parsed.label_items = label_items;
            parsed.editions = articles.len().min(FAME_EDITIONS);
            parsed.kind = Kind::Kept;
        }
        None => parsed.kind = Kind::Unusable,
    }
    parsed
}

/// The card with its labels from `items` as far as `labels` knows them; whether every item was
/// known.
pub fn resolve(mut card: Card, items: &[u32], labels: &Labels) -> (Card, bool) {
    let mut complete = true;
    let mut raw: Vec<&str> = Vec::new();
    for item in items {
        match labels.get(item) {
            Some(Some(label)) => raw.push(label),
            Some(None) => {}
            None => complete = false,
        }
    }
    card.labels = crate::catalogue::labels(raw)
        .into_iter()
        .take(LABEL_ITEMS)
        .collect();
    (card, complete)
}

/// The music level of an item by its identifiers (`music_enrichment::ItemKind`).
fn music_level(item: &hub::Item) -> Option<crate::music::Level> {
    use crate::music::Level;
    use crate::music_enrichment::ItemKind;
    match ItemKind::of(item) {
        ItemKind::Artist => Some(Level::Artist),
        ItemKind::ReleaseGroup | ItemKind::WorkAndGroup => Some(Level::Album),
        ItemKind::Recording => Some(Level::Track),
        _ => None,
    }
}

/// The item as `hubs::wikidata` reads it (its best-rank identifiers), for the tables other
/// sources share.
fn hub_item(entity: Value, qid: &str) -> (hub::Item, Value) {
    let mut wrapped = serde_json::json!({ "entities": {} });
    wrapped["entities"][qid] = entity;
    let item = hub::parse_entities(&wrapped).pop().unwrap_or_default();
    let entity = wrapped["entities"][qid].take();
    (item, entity)
}

/// The card of a kept item and the items its labels come from.
fn card(
    entity: Value,
    qid: &str,
    classes: &[String],
    articles: &[Article],
) -> Option<(Card, Vec<u32>)> {
    let (item, entity) = hub_item(entity, qid);
    let ids = ids(&entity);
    // English first, then the biggest editions: `wikipedia_articles` ranks them so.
    let canonical = &articles[0];
    let labels = &entity["labels"];
    let name = text_in(labels, &NAME_LANGUAGES)
        .map(str::to_owned)
        .or_else(|| {
            labels
                .as_object()
                .into_iter()
                .flatten()
                .find_map(|(_, v)| v["value"].as_str().filter(|v| !v.trim().is_empty()))
                .map(str::to_owned)
        })
        .or_else(|| crate::wikipedia::parse(&canonical.uri).map(|a| a.title.replace('_', " ")))?;
    // Other names: English aliases, then the labels of the big languages, then the rest.
    let mut seen = BTreeSet::from([name.to_lowercase()]);
    let mut other_names = Vec::new();
    let aliases = entity["aliases"]["en"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["value"].as_str());
    let in_languages = NAME_LANGUAGES
        .iter()
        .filter_map(|l| labels[*l]["value"].as_str());
    let others = labels
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, v)| v["value"].as_str());
    for text in aliases.chain(in_languages).chain(others) {
        if other_names.len() >= OTHER_NAMES {
            break;
        }
        if !text.trim().is_empty() && seen.insert(text.to_lowercase()) {
            other_names.push(text.to_owned());
        }
    }
    let description = text_in(&entity["descriptions"], &DESCRIPTION_LANGUAGES).map(str::to_owned);
    let level = music_level(&item);
    // MusicBrainz has an artist for whoever is credited on a recording (a film character, a
    // football team, an air force), so an artist ID makes a `MusicGroup` only of an item that
    // says nothing of its kind (no class, and no class itself by P279), or has a record label
    // (P264).
    let has = |property| !best(&entity, property, 1).is_empty();
    let music = level.filter(|l| {
        *l != crate::music::Level::Artist || (classes.is_empty() && !has("P279")) || has("P264")
    });
    let r#type = item_type(classes, music, point(&entity).is_some());
    let mut keys: Vec<String> = Vec::new();
    let mut links: Vec<String> = Vec::new();
    if let Some(key) = crate::hubs::key::wikidata(qid) {
        keys.push(key);
    }
    // Music at the item's own level: its MusicBrainz key and its service pages.
    if let Some(level) = level {
        let found = crate::music_sources::found(&item, level);
        keys.extend(found.keys.into_iter().map(|k| k.key));
        links.extend(found.links.into_iter().map(|l| l.uri));
    }
    for (property, kind) in [("P402", "relation"), ("P10689", "way"), ("P11693", "node")] {
        if let Some(id) = one_text(&entity, property, digits) {
            keys.push(format!("osm:{kind}/{id}"));
        }
    }
    // Its one IMDb ID of any kind (`media::imdb_any`): a title's keys it, a person's is a link.
    match one_text(&entity, "P345", |v| {
        crate::also_on::media::imdb_any(v).then(|| v.to_owned())
    }) {
        Some(tt) if tt.starts_with("tt") => keys.push(format!("imdb:{tt}")),
        Some(nm) if nm.starts_with("nm") => links.push(format!("https://www.imdb.com/name/{nm}/")),
        _ => {}
    }
    // One ISBN between the ISBN-13 and the ISBN-10: each property's one value, as one key.
    let isbns = ["P212", "P957"].iter().filter_map(|p| {
        one_text(&entity, p, |v| {
            crate::catalogue::stored_key(&format!("isbn:{v}"))
        })
    });
    if let Some(isbn) = crate::hubs::wikidata::single(isbns, |_| true) {
        keys.push(isbn);
    }
    if let Some(doi) = one_text(&entity, "P356", |v| {
        crate::catalogue::stored_key(&format!("doi:{v}"))
    }) {
        keys.push(doi);
    }
    // Its Legal Entity Identifier: the key a GLEIF card holds.
    if let Some(lei) = one_text(&entity, "P1278", |v| {
        crate::catalogue::stored_key(&format!("lei:{v}"))
    }) {
        keys.push(lei);
    }
    // Its work in OpenAlex: the key an OpenAlex card holds.
    if let Some(work) = one_text(&entity, "P10283", |v| {
        crate::catalogue::stored_key(&format!("openalex:{v}"))
    }) {
        keys.push(work);
    }
    // Pages of the item on other services, by its identifiers.
    use crate::lookups::wikidata::{self as lookup, APP, GAME, PLACE};
    for table in [PLACE, APP, GAME] {
        links.extend(
            lookup::links(&entity, table)
                .into_iter()
                .filter(|l| l.site != "Official website")
                .map(|l| l.uri),
        );
    }
    let path = crate::model::type_path(&r#type);
    let is = |t: &str| path.iter().any(|p| p == t);
    // A film or television item by its type, or by an IMDb title or TMDB id whatever its class
    // (one the type table does not list): its film pages key it.
    let film_ids = best(&entity, "P345", 8)
        .iter()
        .any(|v| v.as_str().is_some_and(|t| t.starts_with("tt")))
        || ["P4947", "P4983"]
            .iter()
            .any(|p| !best(&entity, p, 1).is_empty());
    // The table of the item's own kind, and the films table beside it for an item with an IMDb
    // title or a TMDB id (a book or a podcast keeps its own pages too).
    let film_type = is("Movie") || is("TVSeries") || is("TVSeason") || is("TVEpisode");
    let mut media_tables: Vec<&[crate::also_on::media::Property]> = Vec::new();
    if is("Book") || is("BookSeries") {
        use crate::also_on::books::{self, Book};
        media_tables.push(books::WIKIDATA);
        // Its Open Library work or edition, as `also_on::books` keys one.
        keys.extend(match books::open_library(&item) {
            Some(Book::Work(id)) => Some(format!("openlibrary:work:{id}")),
            Some(Book::Edition(id)) => Some(format!("openlibrary:edition:{id}")),
            _ => None,
        });
    } else if is("PodcastSeries") {
        media_tables.push(crate::also_on::podcasts::WIKIDATA);
    }
    if film_type || film_ids {
        media_tables.push(crate::also_on::films::WIKIDATA);
    }
    for table in &media_tables {
        links.extend(
            crate::also_on::media::links(&item, table)
                .into_iter()
                .map(|l| l.uri),
        );
    }
    // The articles first: a card keeps at most `KEYS_CAP` keys, and its editions' articles are
    // the links shared most.
    for article in articles.iter().take(ARTICLE_KEYS) {
        keys.extend(crate::catalogue::link_key(&article.uri));
    }
    // A service page joins the card by its link, and by the keys it names.
    let mut link_set = BTreeSet::new();
    for link in links {
        if !link_set.insert(link.clone()) {
            continue;
        }
        keys.extend(
            crate::catalogue::join::link_keys(&link)
                .into_iter()
                .map(|(key, _)| key),
        );
        keys.extend(crate::catalogue::link_key(&link));
    }
    // The item's one source code repository on a forge (P1324, `Repo::of_values`: spellings of
    // one address are one value, other hosts are left aside, another forge address means none):
    // a related link and its `repo:` key.
    // The same best-rank reader the on-demand step uses (`packages::repo_item`), so both agree.
    let repo = crate::lookups::packages::Repo::of_values(
        crate::lookups::wikidata::best_values(&entity, "P1324")
            .into_iter()
            .take(64),
    );
    if let Some(repo) = &repo {
        keys.push(repo.key().as_str().to_owned());
    }
    let mut related_uris: Vec<String> = best(&entity, "P856", RELATED_SITES * 2)
        .into_iter()
        .filter_map(Value::as_str)
        .filter(|u| {
            url::Url::parse(u)
                .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
        })
        .take(RELATED_SITES)
        .map(str::to_owned)
        .collect();
    related_uris.extend(repo.map(|r| r.url()));
    let editions = articles.len() as f64;
    let fame = ((1.0 + editions).ln() / (1.0 + FAME_EDITIONS as f64).ln()).min(1.0) as f32;
    // The file of its image on Wikimedia Commons: shown only once Commons says it is free
    // (`catalogue::enrichment`).
    let mut details = serde_json::Map::new();
    if let Some(file) = best(&entity, "P18", 8)
        .into_iter()
        .filter_map(Value::as_str)
        .find_map(crate::wikimedia::file_name)
    {
        details.insert("image_file".into(), file.into());
    }
    let genres = best_items(&entity, "P136");
    let label_items: Vec<u32> = genres
        .iter()
        .chain(classes.iter().filter(|c| !NO_LABEL.contains(&c.as_str())))
        .filter_map(|q| qid_number(q))
        .collect::<Vec<_>>();
    let mut seen = BTreeSet::new();
    let label_items = label_items
        .into_iter()
        .filter(|q| seen.insert(*q))
        .take(LABEL_ITEMS)
        .collect();
    Some((
        Card {
            source: String::new(),
            source_id: qid.to_owned(),
            uri: canonical.uri.clone(),
            r#type,
            name,
            other_names,
            description,
            labels: Vec::new(),
            keys,
            related_uris,
            point: point(&entity),
            fame,
            details,
            ids,
        },
        label_items,
    ))
}

/// The item's identifiers as the card keeps them ([`crate::catalogue::Ids`]): each property of
/// datatype `external-id` or `url` with its best-rank values (preferred if any, else normal; never
/// deprecated; no qualifiers or references), under the property's ID, a `url` value only as a web
/// link (never a `mailto:` or `tel:` address, as the email address P968 holds); and each
/// sitelink's title under its site's name (`enwiki`, `commonswiki`, `specieswiki`).
/// `Card::checked` bounds and sorts them.
pub fn ids(entity: &Value) -> crate::catalogue::Ids {
    let mut ids = crate::catalogue::Ids::new();
    for (property, claims) in entity["claims"].as_object().into_iter().flatten() {
        let datatype = crate::hubs::wikidata::datatype(claims);
        if !matches!(datatype, Some("external-id" | "url")) || !valid_property(property) {
            continue;
        }
        let web = |v: &str| {
            let v = v.trim_start().to_ascii_lowercase();
            v.starts_with("https://") || v.starts_with("http://")
        };
        // Every best-rank value (a dump line is bounded), so the sorted ones kept never depend on
        // the order of the item's statements.
        for value in best(entity, property, usize::MAX) {
            if let Some(value) = value.as_str() {
                if datatype == Some("url") && !web(value) {
                    continue;
                }
                crate::catalogue::add_id(&mut ids, property, value);
            }
        }
    }
    for (site, link) in entity["sitelinks"].as_object().into_iter().flatten() {
        if let Some(title) = link["title"].as_str() {
            crate::catalogue::add_id(&mut ids, site, title);
        }
    }
    ids
}
/// A property ID: `P` and a number without leading zeros.
fn valid_property(p: &str) -> bool {
    p.strip_prefix('P').is_some_and(|d| {
        !d.is_empty()
            && d.len() <= 10
            && !d.starts_with('0')
            && d.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The item's coordinate on Earth (P625 with globe Q2), the first at the best rank.
pub(crate) fn point(entity: &Value) -> Option<crate::model::Point> {
    best(entity, "P625", 8).into_iter().find_map(|v| {
        let globe = v["globe"]
            .as_str()
            .unwrap_or("http://www.wikidata.org/entity/Q2");
        if !globe.ends_with("/entity/Q2") {
            return None;
        }
        let (lat, lon) = (v["latitude"].as_f64()?, v["longitude"].as_f64()?);
        ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon))
            .then_some(crate::model::Point { lat, lon })
    })
}

/// The item's type: its first class in [`TYPES`] or [`ENSEMBLES`], else music by its `level`,
/// else `Place` with a point, else `Thing`.
pub fn item_type(classes: &[String], level: Option<crate::music::Level>, point: bool) -> String {
    use crate::music::Level;
    let known = classes.iter().find_map(|c| {
        let listed = TYPES.iter().find(|(q, _)| q == c).map(|(_, t)| *t);
        listed.or_else(|| ENSEMBLES.contains(&c.as_str()).then_some("MusicGroup"))
    });
    if let Some(t) = known {
        return t.to_owned();
    }
    match level {
        Some(Level::Artist) => "MusicGroup",
        Some(Level::Album) => "MusicAlbum",
        Some(Level::Track) => "MusicRecording",
        _ if point => "Place",
        _ => "Thing",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// The fixture's entity lines (`tests/fixtures/wikidata`), by Q-id.
    fn fixture() -> std::collections::BTreeMap<String, Vec<u8>> {
        lines_of("dump-sample.json.bz2")
    }
    fn lines_of(file: &str) -> std::collections::BTreeMap<String, Vec<u8>> {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/wikidata/");
        let packed = std::fs::read(format!("{dir}{file}")).unwrap();
        let mut text = Vec::new();
        std::io::Read::read_to_end(&mut bzip2::read::BzDecoder::new(&packed[..]), &mut text)
            .unwrap();
        text.split(|b| *b == b'\n')
            .filter(|l| l.starts_with(b"{"))
            .map(|l| {
                let v: Value = serde_json::from_slice(l.strip_suffix(b",").unwrap_or(l)).unwrap();
                (v["id"].as_str().unwrap().to_owned(), l.to_vec())
            })
            .collect()
    }
    fn claim(value: Value) -> Value {
        serde_json::json!({"rank": "normal", "mainsnak": {"snaktype": "value", "datavalue": {"value": value}}})
    }
    fn entity(claims: Value) -> Value {
        serde_json::json!({"type": "item", "id": "Q7", "labels": {"en": {"value": "Seven"}},
            "claims": claims, "sitelinks": {"enwiki": {"site": "enwiki", "title": "Seven"}}})
    }

    /// Every type of the table is one Pinakes knows, each class is listed once, and Wikimedia's
    /// own classes and the genre classes are Q-ids.
    #[test]
    fn the_type_table_names_known_types() {
        let mut seen = BTreeSet::new();
        for (class, t) in TYPES {
            assert!(!crate::model::type_path(t).is_empty(), "{t}");
            assert!(
                crate::hubs::qid(class).is_some() && seen.insert(*class),
                "{class}"
            );
        }
        for q in ENSEMBLES {
            assert!(crate::hubs::qid(q).is_some() && seen.insert(q), "{q}");
        }
        for q in WIKIMEDIA_PAGES.iter().chain(&GENRE_CLASSES) {
            assert!(crate::hubs::qid(q).is_some(), "{q}");
        }
    }

    #[test]
    fn wikipedia_editions_by_site_name() {
        for (site, lang) in [
            ("enwiki", Some("en")),
            ("zh_yuewiki", Some("zh-yue")),
            ("be_x_oldwiki", Some("be-tarask")),
            ("simplewiki", Some("simple")),
            ("commonswiki", None),
            ("wikidatawiki", None),
            ("enwikiquote", None),
            ("enwikisource", None),
            ("Enwiki", None),
            ("wiki", None),
            ("e_wiki", None),
        ] {
            assert_eq!(wikipedia_lang(site).as_deref(), lang, "{site}");
        }
    }

    /// The pages of Wikipedia that are no articles, by each edition's own namespaces.
    #[test]
    fn pages_outside_the_articles_are_told_by_the_edition_s_namespaces() {
        for (site, title, internal) in [
            ("enwiki", "Template:Infobox", true),
            ("enwiki", "template:Infobox", true),
            ("enwiki", "Wikipedia:Village pump", true),
            ("enwiki", "Portal:Belgium", true),
            ("enwiki", "Help:IPA/French", true),
            ("ruwiki", "Шаблон:Карточка", true),
            ("ruwiki", "Template:Infobox", true),
            ("dewiki", "Vorlage:Infobox", true),
            ("eswiki", "Wikiproyecto:Pokémon", true),
            ("fiwiki", "Järjestelmäviesti:BabelConfig.json", true),
            // An edition Pinakes does not know yet: the names every MediaWiki has.
            ("xyzwiki", "MediaWiki:Common.css", true),
            ("xyzwiki", "Portal:Belgium", false),
            // Another language's name is no namespace here.
            ("enwiki", "Vorlage:Infobox", false),
            ("enwiki", "2001: A Space Odyssey (film)", false),
            ("enwiki", "Dune: House Corrino", false),
            ("enwiki", "Help!", false),
            ("enwiki", "Template", false),
            ("enwiki", ":Template", false),
            // Namespaces of articles, as the edition says.
            ("eswiki", "Anexo:Primera temporada de Glee", false),
            ("ltwiki", "Sąrašas:Lietuvos miestai", false),
        ] {
            assert_eq!(internal_page(site, title), internal, "{site} {title}");
        }
        let (every, editions) = internal_namespaces();
        assert!(every.len() >= 16 && editions.len() >= 300);
        assert!(!every.contains("") && !editions.values().any(|e| e.contains("")));
        for site in ["enwiki", "dewiki", "zh_yuewiki", "be_x_oldwiki"] {
            assert!(!editions[site].is_empty(), "{site}");
        }
        for site in editions.keys() {
            assert!(wikipedia_lang(site).is_some(), "{site}");
        }
    }

    /// Real items of Wikipedia's own pages whose classes [`WIKIMEDIA_PAGES`] doesn't list make no
    /// card, whatever number of editions they are in; real things do, also with a `:` in a title
    /// or an edition's article in a content namespace.
    #[test]
    fn real_pages_of_the_wikis_are_no_cards() {
        let lines = lines_of("wiki-pages.json.bz2");
        let labels = Labels::new();
        let parse = |id: &str| parse_line(&lines[id], &labels);
        // MediaWiki:BabelConfig.json, Special:Random, a category of a class of its own, and a
        // portal that Luxembourgish Wikipedia, without portals, has among its articles.
        for id in ["Q136746190", "Q135224352", "Q47526498", "Q3247091"] {
            let parsed = parse(id);
            assert_eq!(parsed.kind, Kind::WikimediaPage, "{id}");
            assert!(parsed.card.is_none(), "{id}");
            let entity: Value =
                serde_json::from_slice(lines[id].strip_suffix(b",").unwrap()).unwrap();
            assert!(wikipedia_articles(&entity).is_empty(), "{id}");
        }
        let fame = |editions: f32| (1.0 + editions).ln() / 301f32.ln();
        for (id, uri, editions) in [
            // One article, and project pages about the same day in fourteen other editions.
            (
                "Q118372270",
                "https://en.wikipedia.org/wiki/2027_in_public_domain",
                1,
            ),
            (
                "Q23986557",
                "https://en.wikipedia.org/wiki/Wikipedia_%E2%80%93_The_Missing_Manual",
                11,
            ),
            ("Q283363", "https://en.wikipedia.org/wiki/Glee_season_1", 11),
            (
                "Q20155744",
                "https://en.wikipedia.org/wiki/Grey:_Fifty_Shades_of_Grey_as_Told_by_Christian",
                10,
            ),
        ] {
            let parsed = parse(id);
            assert_eq!(
                (parsed.kind, parsed.editions),
                (Kind::Kept, editions),
                "{id}"
            );
            let card = parsed.card.unwrap();
            assert_eq!(card.uri, uri, "{id}");
            assert!((card.fame - fame(editions as f32)).abs() < 1e-5, "{id}");
        }
        // An article's own edition decides; the other pages key nothing and count for nothing.
        let day = parse("Q118372270").card.unwrap();
        assert_eq!(day.keys.iter().filter(|k| k.starts_with("url:")).count(), 1);
        let glee = parse("Q283363").card.unwrap();
        let anexo = "https://es.wikipedia.org/wiki/Anexo:Primera_temporada_de_Glee";
        assert!(glee
            .keys
            .contains(&crate::catalogue::link_key(anexo).unwrap()));
    }

    /// A page among the articles under a namespace's name counts as one only on an item that is
    /// mostly outside the articles.
    #[test]
    fn a_title_with_a_colon_is_an_article_unless_the_item_is_of_the_wikis() {
        let articles = |titles: &[(&str, &str)]| {
            let mut e = serde_json::json!({"sitelinks": {}});
            for (site, title) in titles {
                e["sitelinks"][*site] = serde_json::json!({"site": site, "title": title});
            }
            let (articles, internal) = wikipedia_pages(&e);
            (articles.len(), internal)
        };
        let de = ("dewiki", "Portal:Belgien");
        let en = ("enwiki", "Portal:Belgium");
        let lb = ("lbwiki", "Portal:Belsch");
        assert_eq!(articles(&[de, en, lb]), (0, 2));
        assert_eq!(articles(&[de, en, ("lbwiki", "Belsch")]), (1, 2));
        assert_eq!(articles(&[de, ("enwiki", "Dune: House Corrino")]), (1, 1));
        assert_eq!(articles(&[lb]), (1, 0));
    }

    /// The English article is the link; without one, the biggest edition the item has.
    #[test]
    fn the_canonical_link_is_english_else_the_biggest_edition() {
        let labels = Labels::new();
        let card = |sitelinks: Value| {
            let mut e = entity(serde_json::json!({}));
            e["sitelinks"] = sitelinks;
            parse_entity(e, &labels).card.map(|c| c.uri)
        };
        assert_eq!(
            card(serde_json::json!({"dewiki": {"site": "dewiki", "title": "Sieben"}, "enwiki": {"site": "enwiki", "title": "Seven (number)"}})).as_deref(),
            Some("https://en.wikipedia.org/wiki/Seven_(number)")
        );
        assert_eq!(
            card(serde_json::json!({"cebwiki": {"site": "cebwiki", "title": "A"}, "frwiki": {"site": "frwiki", "title": "Sept ?"}, "dewiki": {"site": "dewiki", "title": "Sieben"}})).as_deref(),
            Some("https://de.wikipedia.org/wiki/Sieben")
        );
        assert_eq!(
            card(serde_json::json!({"cebwiki": {"site": "cebwiki", "title": "A"}, "alswiki": {"site": "alswiki", "title": "B"}})).as_deref(),
            Some("https://als.wikipedia.org/wiki/B")
        );
        assert_eq!(
            card(serde_json::json!({"frwiki": {"site": "frwiki", "title": "Sept ?"}})).as_deref(),
            Some("https://fr.wikipedia.org/wiki/Sept_%3F")
        );
        assert_eq!(
            card(serde_json::json!({"commonswiki": {"site": "commonswiki", "title": "x"}})),
            None
        );
    }

    /// The item's one source code repository on a forge (P1324, best rank, its spellings one
    /// value) is its `repo:` key and a related link; another forge address beside it (a
    /// repository, an organization's page), or none, gives neither, and values on other hosts
    /// are left aside.
    #[test]
    fn a_source_code_repository_is_a_repo_key_and_a_related_link() {
        let labels = Labels::new();
        let card = |claims: Value| parse_entity(entity(claims), &labels).card.unwrap();
        let mut outranked = claim("https://github.com/BurntSushi/other".into());
        outranked["rank"] = "deprecated".into();
        let one = card(serde_json::json!({"P1324": [
            claim("https://github.com/BurntSushi/ripgrep.git".into()),
            claim("https://github.com/burntsushi/ripgrep/".into()),
            claim("git://github.com/BurntSushi/ripgrep.git".into()),
            claim("https://code.example/ripgrep".into()),
            outranked,
        ]}));
        assert!(
            one.keys
                .contains(&"repo:github.com/burntsushi/ripgrep".to_owned()),
            "{:?}",
            one.keys
        );
        assert_eq!(one.related_uris, ["https://github.com/BurntSushi/ripgrep"]);
        let two = card(serde_json::json!({"P1324": [
            claim("https://github.com/BurntSushi/ripgrep".into()),
            claim("https://gitlab.com/burntsushi/ripgrep".into()),
        ]}));
        assert!(
            !two.keys.iter().any(|k| k.starts_with("repo:")),
            "{:?}",
            two.keys
        );
        assert!(two.related_uris.is_empty());
        // An organization's page beside the repository: no repository of its own.
        let org = card(serde_json::json!({"P1324": [
            claim("https://github.com/BurntSushi/ripgrep".into()),
            claim("https://github.com/BurntSushi".into()),
        ]}));
        assert!(
            !org.keys.iter().any(|k| k.starts_with("repo:")),
            "{:?}",
            org.keys
        );
    }

    /// A key comes only from a property with one best-rank valid value: two values (or two
    /// spellings) are no key, a deprecated one doesn't count, a preferred one wins.
    #[test]
    fn keys_come_from_one_best_rank_value() {
        let labels = Labels::new();
        let keys = |claims: Value| parse_entity(entity(claims), &labels).card.unwrap().keys;
        let one = keys(serde_json::json!({"P402": [claim("1682248".into())]}));
        assert!(one.contains(&"osm:relation/1682248".to_owned()), "{one:?}");
        let two = keys(serde_json::json!({"P402": [claim("1".into()), claim("2".into())]}));
        assert!(!two.iter().any(|k| k.starts_with("osm:")), "{two:?}");
        let mut deprecated = claim("2".into());
        deprecated["rank"] = "deprecated".into();
        let mut preferred = claim("3".into());
        preferred["rank"] = "preferred".into();
        let ranked = keys(
            serde_json::json!({"P402": [claim("1".into()), deprecated.clone()], "P10689": [claim("5".into()), preferred]}),
        );
        assert!(
            ranked.contains(&"osm:relation/1".to_owned())
                && ranked.contains(&"osm:way/3".to_owned()),
            "{ranked:?}"
        );
        let bad = keys(
            serde_json::json!({"P402": [claim("01".into())], "P345": [claim("tt12".into())], "P356": [claim("not a doi".into())], "P212": [claim("123".into())]}),
        );
        assert_eq!(
            bad.iter()
                .filter(|k| !k.starts_with("url:"))
                .collect::<Vec<_>>(),
            ["wikidata:Q7"]
        );
        // A LEI (P1278) with valid check digits, in any letter case; one that fails them is none.
        let lei = keys(serde_json::json!({"P1278": [claim("ky37lus27qqx7bb93l28".into())]}));
        assert!(
            lei.contains(&"lei:KY37LUS27QQX7BB93L28".to_owned()),
            "{lei:?}"
        );
        let lei = keys(serde_json::json!({"P1278": [claim("KY37LUS27QQX7BB93L29".into())]}));
        assert!(!lei.iter().any(|k| k.starts_with("lei:")), "{lei:?}");
        let isbn = keys(
            serde_json::json!({"P212": [claim("978-0-14-032872-1".into())], "P957": [claim("0-14-032872-6".into())], "P356": [claim("10.1038/Nature12373".into())]}),
        );
        assert!(
            isbn.contains(&"isbn:9780140328721".to_owned())
                && isbn.contains(&"doi:10.1038/nature12373".to_owned()),
            "{isbn:?}"
        );
        let other = keys(
            serde_json::json!({"P212": [claim("978-0-14-032872-1".into())], "P957": [claim("0-306-40615-2".into())]}),
        );
        assert!(
            !other.iter().any(|k| k.starts_with("isbn:")),
            "two books' ISBNs: {other:?}"
        );
    }

    /// The catalogue reads ranks as every Wikidata reader does (`hubs::wikidata::best`): a
    /// statement without a rank is normal, and a preferred "unknown value" statement leaves the
    /// normal values out, as Wikidata's own best rank does.
    #[test]
    fn ranks_are_read_by_the_hubs_rule() {
        let labels = Labels::new();
        let keys = |claims: Value| parse_entity(entity(claims), &labels).card.unwrap().keys;
        let mut unranked = claim("1682248".into());
        unranked.as_object_mut().unwrap().remove("rank");
        let one = keys(serde_json::json!({"P402": [unranked]}));
        assert!(one.contains(&"osm:relation/1682248".to_owned()), "{one:?}");
        let unknown =
            serde_json::json!({"rank": "preferred", "mainsnak": {"snaktype": "somevalue"}});
        let none = keys(serde_json::json!({"P402": [unknown, claim("1682248".into())]}));
        assert!(!none.iter().any(|k| k.starts_with("osm:")), "{none:?}");
        let mut no_snaktype = claim("5".into());
        no_snaktype["mainsnak"]
            .as_object_mut()
            .unwrap()
            .remove("snaktype");
        let way = keys(serde_json::json!({"P10689": [no_snaktype]}));
        assert!(way.contains(&"osm:way/5".to_owned()), "{way:?}");
    }

    /// Labels: genres then classes, each as a tag label, the human class left out; an item not
    /// known yet makes the card incomplete.
    #[test]
    fn labels_come_from_genres_and_classes() {
        let mut labels = Labels::new();
        labels.insert(11399, Some("rock-music".into()));
        labels.insert(482994, Some("album".into()));
        labels.insert(9, None);
        let e = entity(serde_json::json!({
            "P136": [claim(serde_json::json!({"id": "Q11399"})), claim(serde_json::json!({"id": "Q9"}))],
            "P31": [claim(serde_json::json!({"id": "Q5"})), claim(serde_json::json!({"id": "Q482994"})), claim(serde_json::json!({"id": "Q404"}))]
        }));
        let parsed = parse_entity(e, &labels);
        assert_eq!(parsed.label_items, [11399, 9, 482994, 404]);
        let card = parsed.card.unwrap();
        assert_eq!(card.labels, ["rock-music", "album"]);
        assert_eq!(card.r#type, "Person");
        let (_, complete) = resolve(card.clone(), &parsed.label_items, &labels);
        assert!(!complete);
        labels.insert(404, Some("thing".into()));
        let (card, complete) = resolve(card, &parsed.label_items, &labels);
        assert!(complete);
        assert_eq!(card.labels, ["rock-music", "album", "thing"]);
    }

    /// A class or a genre gives its own label for the cards naming it, also without an article.
    #[test]
    fn classes_and_genres_give_their_labels() {
        let labels = Labels::new();
        let mut genre =
            entity(serde_json::json!({"P31": [claim(serde_json::json!({"id": "Q188451"}))]}));
        genre["id"] = "Q11399".into();
        genre["labels"] = serde_json::json!({"en": {"value": "Rock Music"}});
        genre["sitelinks"] = serde_json::json!({});
        let parsed = parse_entity(genre, &labels);
        assert_eq!(parsed.label, Some((11399, Some("rock-music".into()))));
        assert_eq!(parsed.kind, Kind::NoArticle);
        let mut class =
            entity(serde_json::json!({"P279": [claim(serde_json::json!({"id": "Q1"}))]}));
        class["labels"] =
            serde_json::json!({"mul": {"value": "a label far longer than twenty characters"}});
        assert_eq!(parse_entity(class, &labels).label, Some((7, None)));
        assert_eq!(
            parse_entity(entity(serde_json::json!({})), &labels).label,
            None
        );
    }

    /// A MusicBrainz artist ID alone makes no `MusicGroup` (MusicBrainz has an artist for a film
    /// character or a football team); a musical ensemble's class does, with or without the ID, and
    /// so does a record label beside the ID, or the ID of an item that says nothing of its kind.
    /// The ID stays the card's key and identifier.
    #[test]
    fn a_musicbrainz_artist_is_a_music_group_by_its_class_or_its_label() {
        let id = |v: &str| {
            serde_json::json!({"rank": "normal", "mainsnak": {"snaktype": "value",
                "datatype": "external-id", "datavalue": {"value": v, "type": "string"}}})
        };
        const MBID: &str = "a74b1b7f-71a5-4011-9441-d0b5e4122711";
        let card = |classes: &[&str], artist: bool, label: bool| {
            let mut claims = serde_json::json!({});
            if classes == ["subclass"] {
                claims["P279"] = serde_json::json!([claim(serde_json::json!({"id": "Q11028"}))]);
            }
            let classes = classes.iter().filter(|c| **c != "subclass");
            claims["P31"] = classes
                .map(|c| claim(serde_json::json!({"id": c})))
                .collect();
            if artist {
                claims["P434"] = serde_json::json!([id(MBID)]);
            }
            if label {
                claims["P264"] = serde_json::json!([claim(serde_json::json!({"id": "Q183387"}))]);
            }
            parse_entity(entity(claims), &Labels::new()).card.unwrap()
        };
        // A superhero (Q188784), a business conglomerate (Q778575), a concept ("data": no class,
        // a subclass of information).
        for classes in [&["Q188784"][..], &["Q778575"], &["subclass"]] {
            let bare = card(classes, true, false);
            assert_eq!(bare.r#type, "Thing", "{classes:?}");
            assert!(bare.keys.contains(&format!("mb:artist:{MBID}")));
            assert_eq!(bare.ids["P434"], [MBID]);
            assert_eq!(card(classes, true, true).r#type, "MusicGroup");
            assert_eq!(card(classes, false, true).r#type, "Thing");
        }
        // A girl group, an orchestra, a musical group; a class the table types otherwise wins.
        for class in ["Q641066", "Q42998", "Q215380"] {
            assert_eq!(card(&[class], true, false).r#type, "MusicGroup", "{class}");
            assert_eq!(card(&[class], false, false).r#type, "MusicGroup", "{class}");
        }
        assert_eq!(card(&["Q5"], true, true).r#type, "Person");
        // An item with nothing but the ID.
        assert_eq!(card(&[], true, false).r#type, "MusicGroup");
        assert_eq!(card(&[], false, false).r#type, "Thing");
    }

    /// The real entities of the fixture: what each kind of line gives.
    /// An item with only a TMDB movie id (no IMDb title, a class the type table doesn't list) is
    /// keyed by its TMDB page, so a shared TMDB link joins it; its articles' keys come before its
    /// service pages' (a card keeps at most `KEYS_CAP` keys).
    #[test]
    fn a_tmdb_id_keys_the_tmdb_page_after_the_articles() {
        let labels = Labels::new();
        let id = |v: &str| {
            serde_json::json!({"rank": "normal", "mainsnak": {"snaktype": "value",
                "datatype": "external-id", "datavalue": {"value": v, "type": "string"}}})
        };
        let mut e = entity(serde_json::json!({
            "P31": [claim(serde_json::json!({"id": "Q99999999"}))],
            "P4947": [id("603")]
        }));
        e["sitelinks"]["dewiki"] = serde_json::json!({"site": "dewiki", "title": "Sieben"});
        let card = parse_entity(e.clone(), &labels).card.unwrap();
        let tmdb = crate::catalogue::link_key("https://www.themoviedb.org/movie/603").unwrap();
        // A TV id alike: its TMDB series page.
        let mut tv = e;
        tv["claims"] = serde_json::json!({
            "P31": [claim(serde_json::json!({"id": "Q99999999"}))],
            "P4983": [id("1396")]
        });
        let tv = parse_entity(tv, &labels).card.unwrap();
        let series = crate::catalogue::link_key("https://www.themoviedb.org/tv/1396").unwrap();
        assert!(tv.keys.contains(&series), "{:?}", tv.keys);
        let at = |k: &String| card.keys.iter().position(|x| x == k).unwrap();
        assert!(card.keys.contains(&tmdb), "{:?}", card.keys);
        for article in [
            "https://en.wikipedia.org/wiki/Seven",
            "https://de.wikipedia.org/wiki/Sieben",
        ] {
            let key = crate::catalogue::link_key(article).unwrap();
            assert!(at(&key) < at(&tmdb), "{:?}", card.keys);
        }
    }

    /// A podcast (or a book) with an IMDb title keeps its own service pages as keys beside its
    /// IMDb page.
    #[test]
    fn a_podcast_with_an_imdb_title_keeps_its_podcast_pages() {
        let labels = Labels::new();
        // Identifiers as the dump has them: external ids.
        let id = |v: &str| {
            serde_json::json!({"rank": "normal", "mainsnak": {"snaktype": "value",
                "datatype": "external-id", "datavalue": {"value": v, "type": "string"}}})
        };
        let e = entity(serde_json::json!({
            "P31": [claim(serde_json::json!({"id": "Q24634210"}))],
            "P5916": [id("0123456789abcdefABCDEF")],
            "P345": [id("tt0000001")]
        }));
        let card = parse_entity(e, &labels).card.unwrap();
        assert_eq!(card.r#type, "PodcastSeries");
        for page in [
            "https://open.spotify.com/show/0123456789abcdefABCDEF",
            "https://www.imdb.com/title/tt0000001/",
        ] {
            let key = crate::catalogue::link_key(page).unwrap();
            assert!(card.keys.contains(&key), "{page} {:?}", card.keys);
        }
    }

    /// Real film and television items of the classes the type table lists
    /// (`fixtures/wikidata/films.json`, read from the API) take their type, and their IMDb title
    /// page keys the card, so a shared IMDb link joins it; an item of a class the table doesn't
    /// list is keyed by its IMDb page all the same.
    #[test]
    fn real_films_and_series_are_typed_and_keyed_by_their_imdb_page() {
        let films: std::collections::BTreeMap<String, Value> = serde_json::from_str(
            &std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/wikidata/films.json"
            ))
            .unwrap(),
        )
        .unwrap();
        let labels = Labels::new();
        let card_of = |entity: &Value| {
            parse_line(&serde_json::to_vec(entity).unwrap(), &labels)
                .card
                .unwrap()
        };
        // The title's IMDb page; none for an id that names a part of a title (a season's
        // `tt…/episodes/?season=3`).
        let imdb_key = |entity: &Value| {
            let id = entity["claims"]["P345"][0]["mainsnak"]["datavalue"]["value"]
                .as_str()
                .unwrap()
                .to_owned();
            (id.len() > 2 && id[2..].bytes().all(|b| b.is_ascii_digit())).then(|| {
                crate::catalogue::link_key(&format!("https://www.imdb.com/title/{id}/")).unwrap()
            })
        };
        for (class, r#type) in [
            ("Q29168811", "Movie"),
            ("Q24862", "Movie"),
            ("Q17517379", "Movie"),
            ("Q226730", "Movie"),
            ("Q1259759", "TVSeries"),
            ("Q117467246", "TVSeries"),
            ("Q15416", "TVSeries"),
            ("Q526877", "TVSeries"),
            ("Q3464665", "TVSeason"),
        ] {
            let entity = &films[class];
            let card = card_of(entity);
            assert_eq!(card.r#type, r#type, "{class}");
            if let Some(key) = imdb_key(entity) {
                assert!(card.keys.contains(&key), "{class} {:?}", card.keys);
            }
        }
        let mut other = films["Q29168811"].clone();
        other["claims"]["P31"] = serde_json::json!([claim(serde_json::json!({"id": "Q99999999"}))]);
        let card = card_of(&other);
        assert!(!crate::model::type_path(&card.r#type)
            .iter()
            .any(|t| t == "Movie"));
        assert!(
            card.keys.contains(&imdb_key(&other).unwrap()),
            "{:?}",
            card.keys
        );
    }

    #[test]
    fn real_entities_become_the_cards_they_should() {
        let lines = fixture();
        let labels = Labels::new();
        let parse = |id: &str| parse_line(&lines[id], &labels);
        assert_eq!(parse("Q5063").kind, Kind::NoArticle);
        assert_eq!(parse("Q2041").kind, Kind::WikimediaPage);
        assert_eq!(parse("Q3263").kind, Kind::WikimediaPage);
        assert_eq!(parse("Q4829").kind, Kind::WikimediaPage);
        assert_eq!(parse("P136").kind, Kind::Other);
        let adams = parse("Q42").card.unwrap();
        assert_eq!(adams.uri, "https://en.wikipedia.org/wiki/Douglas_Adams");
        assert!(adams.other_names.len() <= 15 && !adams.other_names.is_empty());
        assert_eq!(
            adams.description.as_deref().map(|d| d.contains("writer")),
            Some(true)
        );
        let row = adams
            .checked(crate::catalogue::Catalogue::Wikidata)
            .unwrap();
        assert!(row.keys.len() <= crate::catalogue::KEYS_CAP);
        // The ARTICLE_KEYS biggest editions are keyed.
        let articles = row.keys.iter().filter(|k| k.starts_with("url:")).count();
        assert!(articles >= ARTICLE_KEYS, "{articles}");
        let app = parse("Q171477").card.unwrap();
        assert!(
            app.keys.contains(&"android:org.videolan.vlc".to_owned())
                || app.keys.iter().any(|k| k.starts_with("url:")),
            "{:?}",
            app.keys
        );
        for (id, line) in &lines {
            let parsed = parse_line(line, &labels);
            if let Some(card) = parsed.card {
                assert!(
                    card.checked(crate::catalogue::Catalogue::Wikidata).is_ok(),
                    "{id}"
                );
                assert_eq!(card.source_id, *id);
            }
        }
    }

    /// Every identifier and link property is kept at its best rank (all its values, never a
    /// deprecated one, none when the best rank says "no value"), with every sitelink; other
    /// datatypes are not, nor a link that is no web page (an email address).
    #[test]
    fn ids_keep_every_identifier_link_and_sitelink() {
        let labels = Labels::new();
        let snak = |datatype: &str, value: Value, rank: &str| {
            serde_json::json!({"rank": rank, "mainsnak": {"snaktype": "value", "datatype": datatype,
                "datavalue": {"value": value}}})
        };
        let mut e = entity(serde_json::json!({
            "P846": [snak("external-id", "2435099".into(), "normal"), snak("external-id", "999".into(), "deprecated")],
            "P214": [snak("external-id", "113230702".into(), "normal"), snak("external-id", "1".into(), "preferred"),
                     snak("external-id", "2".into(), "preferred")],
            "P856": [snak("url", "https://example.org/".into(), "normal")],
            "P968": [snak("url", "mailto:someone@example.org".into(), "normal")],
            "P227": [snak("external-id", "4".into(), "normal"),
                     serde_json::json!({"rank": "preferred", "mainsnak": {"snaktype": "novalue", "datatype": "external-id"}})],
            "P31": [snak("wikibase-item", serde_json::json!({"id": "Q5"}), "normal")],
            "P1476": [snak("monolingualtext", serde_json::json!({"text": "x", "language": "en"}), "normal")],
            "P0": [snak("external-id", "bad property".into(), "normal")]
        }));
        e["sitelinks"]["commonswiki"] =
            serde_json::json!({"site": "commonswiki", "title": "Category:Seven"});
        e["sitelinks"]["specieswiki"] =
            serde_json::json!({"site": "specieswiki", "title": "Septem"});
        let card = parse_entity(e, &labels).card.unwrap();
        let want: crate::catalogue::Ids = [
            ("P846", vec!["2435099"]),
            ("P214", vec!["1", "2"]),
            ("P856", vec!["https://example.org/"]),
            ("enwiki", vec!["Seven"]),
            ("commonswiki", vec!["Category:Seven"]),
            ("specieswiki", vec!["Septem"]),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into_iter().map(str::to_owned).collect()))
        .collect();
        assert_eq!(card.ids, want);
        // Stored as they are, and part of the content hash.
        let row = card.checked(crate::catalogue::Catalogue::Wikidata).unwrap();
        assert_eq!(row.ids, want);
        // Sorted when stored: a reorder at the source is no change.
        let mut reordered = card.clone();
        reordered.ids.get_mut("P214").unwrap().reverse();
        assert_eq!(
            reordered
                .checked(crate::catalogue::Catalogue::Wikidata)
                .unwrap()
                .content_hash,
            row.content_hash
        );
        let mut less = card.clone();
        less.ids.remove("P846");
        assert_ne!(
            less.checked(crate::catalogue::Catalogue::Wikidata)
                .unwrap()
                .content_hash,
            row.content_hash
        );
    }

    /// The real Douglas Adams (Q42): his GBIF-less person item keeps his VIAF, ISNI, GND, IMDb and
    /// MusicBrainz identifiers and his articles, in a few kilobytes.
    #[test]
    fn a_real_item_keeps_its_identifiers() {
        let lines = fixture();
        let adams = parse_line(&lines["Q42"], &Labels::new()).card.unwrap();
        for p in ["P214", "P213", "P227", "P345", "P434", "enwiki", "dewiki"] {
            assert!(adams.ids.contains_key(p), "{p}: {:?}", adams.ids.keys());
        }
        assert_eq!(adams.ids["P345"], ["nm0010930"]);
        let row = adams
            .checked(crate::catalogue::Catalogue::Wikidata)
            .unwrap();
        for (scheme, values) in &adams.ids {
            let mut sorted = values.clone();
            sorted.sort();
            sorted.dedup();
            assert_eq!(row.ids[scheme], sorted, "nothing cut: {scheme}");
        }
        assert_eq!(row.ids.len(), adams.ids.len(), "no scheme cut");
        let size = crate::catalogue::jsonb_text_len(&serde_json::to_value(&row.ids).unwrap());
        assert!(size < crate::catalogue::IDS_CAP, "{size}");
    }

    #[test]
    fn lines_without_a_site_a_subclass_or_a_genre_are_not_parsed() {
        assert!(!worth_parsing(
            br#"{"type":"item","id":"Q1","sitelinks":{}}"#
        ));
        assert!(worth_parsing(
            br#"{"sitelinks":{"enwiki":{"site":"enwiki","title":"A"}}}"#
        ));
        assert!(worth_parsing(br#"{"claims":{"P279":[]}}"#));
        assert!(worth_parsing(br#"{"x":{"id":"Q188451"}}"#));
        let labels = Labels::new();
        for line in [&b"["[..], b"]", b"", b"  ", b"\n"] {
            assert_eq!(parse_line(line, &labels).kind, Kind::Other);
        }
        assert_eq!(parse_line(br#"{"site" nope"#, &labels).kind, Kind::Bad);
        assert_eq!(parse_line(br#"{"type":"item","id":"Q0","sitelinks":{"enwiki":{"site":"enwiki","title":"A"}}},"#, &labels).kind, Kind::Other);
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

        /// Fuzz: any bytes, and any real line cut or with bytes changed, parse to a kind without
        /// a panic, and a card made is one the table stores.
        #[test]
        fn any_line_parses_without_a_panic(
            noise in proptest::collection::vec(any::<u8>(), 0..512),
            pick in 0usize..42,
            cut in 0.0f64..1.0,
            flips in proptest::collection::vec((0.0f64..1.0, any::<u8>()), 0..8),
        ) {
            let labels = Labels::new();
            let _ = parse_line(&noise, &labels);
            let lines: Vec<Vec<u8>> = FIXTURE.values().cloned().collect();
            let mut line = lines[pick % lines.len()].clone();
            line.truncate(((line.len() as f64) * cut) as usize);
            for (at, b) in flips {
                if !line.is_empty() {
                    let i = ((line.len() - 1) as f64 * at) as usize;
                    line[i] = b;
                }
            }
            if let Some(card) = parse_line(&line, &labels).card {
                prop_assert!(card.checked(crate::catalogue::Catalogue::Wikidata).is_ok());
            }
        }

        /// Any title of an article makes a canonical link that `wikipedia::parse` reads back
        /// as itself, whose link key is the card's own.
        #[test]
        fn article_links_are_their_own_canonical_form(
            // MediaWiki titles never hold these, nor a `%` (a percent-escape is no title).
            title in "[^#<>\\[\\]{}|%\\x00-\\x1f]{1,60}",
            lang in prop::sample::select(vec!["enwiki", "dewiki", "zh_yuewiki", "be_x_oldwiki", "simplewiki"]),
        ) {
            let e = serde_json::json!({"sitelinks": {lang: {"site": lang, "title": title}}});
            for a in wikipedia_articles(&e) {
                let again = crate::wikipedia::parse(&a.uri).unwrap();
                prop_assert_eq!(&again.canonical, &a.uri);
                prop_assert!(crate::catalogue::link_key(&a.uri).is_some());
            }
        }

        /// Whatever labels the label items carry, a card's labels are valid tag labels, each
        /// once, at most 16.
        #[test]
        fn resolved_labels_are_valid_tag_labels(raw in proptest::collection::vec("\\PC{0,30}", 0..40)) {
            let mut labels = Labels::new();
            let items: Vec<u32> = (1..=raw.len() as u32).collect();
            for (n, l) in items.iter().zip(&raw) {
                labels.insert(*n, crate::catalogue::label(l).map(String::into_boxed_str));
            }
            let (card, _) = resolve(Card::default(), &items, &labels);
            prop_assert!(card.labels.len() <= LABEL_ITEMS);
            let set: BTreeSet<String> = card.labels.iter().cloned().collect();
            prop_assert_eq!(set.len(), card.labels.len());
            for l in &card.labels {
                let made = crate::catalogue::label(l);
                prop_assert_eq!(made.as_deref(), Some(l.as_str()));
            }
        }
    }

    static FIXTURE: std::sync::LazyLock<std::collections::BTreeMap<String, Vec<u8>>> =
        std::sync::LazyLock::new(fixture);
}
