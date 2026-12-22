//! Images and links for the cards of imported catalogue items, from other catalogues and from the
//! open databases Pinakes reads, by exact identifiers.
//!
//! What a card gains is put on it when it is read; nothing here writes a resource, a key or an
//! also-on row:
//!
//! - **Other catalogues' cards** that share an exact key with it ([`plans`]): their image when it
//!   has none, and, on a card nobody shared, an `also_on` entry each. A key joins only when it
//!   names one card in each catalogue, and one card of a catalogue at most is matched.
//! - **Stored answers** (`catalogue_enrichment`): what another database said about one identifier
//!   ([`Ask`]): an image with its credit, and the identifier's pages elsewhere. A film's poster
//!   comes from the also-on source that fills films (TMDB, while the operator has it on), a
//!   book's cover from Open Library (an OpenAlex book's by the ISBNs OpenAlex's own record names),
//!   a release's from the Cover Art Archive, a podcast's from Apple's lookup, and any item's from its Wikidata item's image (P18). An image on Wikimedia
//!   Commons is only taken with its free licence and its credit ([`wikimedia::credited_image`]).
//!
//! The answers are read when someone opens a card ([`Reader`]): once per identifier, in the
//! background, a few cards at once; the read that asked waits a moment for a first answer. A
//! search or a lookup asks no other service: it shows what is stored, and names the cards it
//! showed without an image to the background fill ([`fill`]), which asks about them and about the
//! best known cards of each type. With every catalogue off nothing here reads or asks anything.
//!
//! OpenStreetMap's values stay in its own cards (ODbL): an answer is stored under the open
//! identifier alone (`wikidata:Q…`, `commons:…`), never with the object that named it, and no
//! other catalogue's card takes anything from an OpenStreetMap card but its link.
use super::Catalogue;
use crate::{
    also_on::{self, books, podcasts},
    api::{self, AlsoOn, Card},
    config::Config,
    hubs::{cover_art, MbKind},
    lookups::papers,
    model::{self, Credit, CreditField, CreditProvider, Point, ResourceMeta},
    resolver::egress::{Egress, FetchOptions, Fetched},
    wikimedia::{self, Found},
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{watch, Semaphore};

pub mod fill;

/// How long an answer with an image is kept before opening a card asks again, and one without.
const KEEP_DAYS: i32 = 30;
const KEEP_MISSING_DAYS: i32 = 7;
/// How long the values of a provider that limits it (TMDB: six months) show after the read that
/// gave them, as on a shared card, and how long after it was due an answer without an image is
/// deleted. Other answers stay, so a search keeps showing them.
const KEEP_LIMITED_DAYS: i32 = 60;
const FORGET_DAYS: i32 = 30;
/// The first wait after a read that failed, doubled to a day at most.
const RETRY_SECS: i32 = 60;
/// The longest one card's reads take, all together.
const READS_LIMIT: Duration = Duration::from_secs(30);
/// The most identifiers asked about for one card, and links kept of one answer.
const ASKS: usize = 6;
const LINKS: usize = 32;
/// The most holders read of one key: more than there are catalogues, so two are of the same one.
const HOLDERS: i64 = 20;

/// One question: what a database says about an identifier, `key` its row in
/// `catalogue_enrichment`.
#[derive(Clone, Debug, PartialEq)]
struct Ask {
    key: String,
    /// The card's type: a film's poster is taken for the same kind of title only.
    type_name: String,
}
/// What a database answered.
#[derive(Debug, Default)]
struct Answer {
    image: Option<(String, Option<Credit>)>,
    links: Vec<Link>,
    /// The OpenStreetMap objects a Wikidata item names (`osm:way/1`) and its coordinate, from its
    /// own statements.
    keys: Vec<String>,
    point: Option<Point>,
    /// A part went unread: asked again soon.
    partial: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Link {
    uri: String,
    site: String,
    via: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
}
/// A stored answer.
#[derive(Clone, Debug, sqlx::FromRow)]
struct Stored {
    key: String,
    image: Option<String>,
    image_credit: Option<Value>,
    links: Value,
    keys: Vec<String>,
    lon: Option<f64>,
    lat: Option<f64>,
    due: bool,
}
impl Stored {
    /// Its image and credit, unless the source that gave it no longer runs here.
    fn image(&self, config: &Config) -> Option<(String, Option<Credit>)> {
        let image = self.image.as_deref().and_then(image_url)?;
        let credit = match &self.image_credit {
            // A credit this build can't read: the image is not shown without it.
            Some(credit) => Some(serde_json::from_value::<Credit>(credit.clone()).ok()?),
            None => None,
        };
        let gone = credit.as_ref().is_some_and(|c| {
            c.provider.from_facts() && !fillers(config).any(|(_, p)| p == c.provider)
        });
        (!gone).then_some((image, credit))
    }
}
/// The names of the sources whose images show only while they run: a search's ETag names them.
pub fn sources(config: &Config) -> Vec<&'static str> {
    fillers(config).map(|(_, p)| p.name()).collect()
}
/// The also-on sources that fill a card's image and run here, with the provider they credit.
fn fillers(
    config: &Config,
) -> impl Iterator<Item = (&'static Arc<dyn also_on::Source>, CreditProvider)> + '_ {
    also_on::registered().iter().filter_map(|source| {
        let provider = source.terms()?.fills_as?;
        also_on::runs(config, source.as_ref()).then_some((source, provider))
    })
}
/// An image's address: `https` on a public host, bounded, without a credential.
fn image_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    (raw.len() <= 2048
        && !crate::capability::contains_credential(raw)
        && crate::sources::web_url(raw)
            .is_some_and(|u| u.scheme() == "https" && crate::model::public_host(&u)))
    .then(|| raw.to_owned())
}

/// A catalogue card as the matching reads it.
#[derive(Clone, Debug, sqlx::FromRow)]
struct Held {
    id: i64,
    catalogue: String,
    source_id: String,
    uri: String,
    #[sqlx(rename = "type")]
    type_name: String,
    keys: Vec<String>,
    image: Option<String>,
    site: Option<String>,
    /// Its image's file on Wikimedia Commons, as its source names it.
    file: Option<String>,
    /// The release group a MusicBrainz recording is on.
    group: Option<String>,
    /// An OpenStreetMap object's `wikidata` tag.
    item: Option<String>,
    /// The OpenStreetMap nodes, ways and relations a Wikidata item names, all of them (its keys
    /// hold one it names alone).
    named: Value,
    lon: Option<f64>,
    lat: Option<f64>,
}
const HELD: &str = "c.id,c.catalogue,c.source_id,c.uri,c.type,c.keys,c.details#>>'{card,image}' AS image,c.details#>>'{card,site}' AS site,c.details->>'image_file' AS file,c.details->>'release_group' AS \"group\",c.details#>>'{tags,wikidata}' AS item,jsonb_build_object('node',c.ids->'P11693','way',c.ids->'P10689','relation',c.ids->'P402') AS named,ST_X(c.point) AS lon,ST_Y(c.point) AS lat";
impl Held {
    fn osm(&self) -> bool {
        self.catalogue == Catalogue::Osm.name()
    }
    /// The item its `wikidata` tag names, as a key.
    fn tagged(&self) -> Option<String> {
        let qid = crate::lookups::places::wikidata_tag(self.item.as_deref()?.trim())?;
        crate::hubs::key::wikidata(qid)
    }
    /// The OpenStreetMap objects it names, when it is a Wikidata item.
    fn objects(&self) -> Vec<String> {
        let keys = self.keys.iter().filter(|k| k.starts_with("osm:")).cloned();
        let ids = self.named.as_object().into_iter().flatten();
        keys.chain(ids.flat_map(|(kind, ids)| {
            let ids = ids.as_array().into_iter().flatten();
            ids.filter_map(Value::as_str)
                .map(move |id| format!("osm:{kind}/{id}"))
        }))
        .collect()
    }
    /// The keys it may share with another catalogue's card: not its links (`url:`), nor a key that
    /// only relates two things (`join::relating`).
    fn joins(&self) -> impl Iterator<Item = &String> {
        self.keys
            .iter()
            .filter(|k| !k.starts_with("url:") && !super::join::relating(k))
    }
    /// Its own image, when it can be shown on another card: not one of a catalogue whose licence
    /// asks for a credit the other card would not carry.
    fn lent(&self) -> Option<String> {
        let credited = Catalogue::parse(&self.catalogue).is_none_or(|c| c.attribution().is_some());
        (!credited).then(|| super::artwork(self.image.as_deref()?))?
    }
    /// What to ask about it, best first: the database of its kind, its own image's file, its
    /// Wikidata item. None of its keys that another card of its catalogue holds too (`doubled`):
    /// such a key names neither.
    fn asks(&self, doubled: &HashSet<(String, String)>) -> Vec<Ask> {
        let own = |prefix: &str| {
            let mut keys = self.keys.iter().filter(|k| k.starts_with(prefix));
            keys.find(|k| !doubled.contains(&(self.catalogue.clone(), (*k).clone())))
                .cloned()
        };
        let path = model::type_path(&self.type_name);
        let is = |types: &[&str]| path.iter().any(|t| types.contains(&t.as_str()));
        let mut keys: Vec<&str> = vec![];
        if is(&["Movie", "TVSeries"]) {
            keys.push("imdb:tt");
        }
        if is(&["Book"]) {
            keys.extend(["openlibrary:edition:", "isbn:", "openlibrary:work:"]);
        }
        if is(&["PodcastSeries"]) {
            keys.push("podcast:apple:");
        }
        if is(&["MusicAlbum"]) {
            keys.extend(["mb:release-group:", "mb:release:"]);
        }
        let mut asks: Vec<String> = keys.into_iter().filter_map(own).collect();
        // Open Library's editions of the book OpenAlex knows by this ID.
        let work = own("openalex:W").filter(|_| is(&["Book"]));
        asks.extend(work.map(|work| format!("openlibrary:{work}")));
        // A recording's cover is its release group's.
        let group = self.group.as_deref().filter(|_| is(&["MusicRecording"]));
        asks.extend(group.and_then(|g| crate::hubs::key::mb(MbKind::ReleaseGroup, g)));
        let file = self.file.as_deref().and_then(wikimedia::file_name);
        asks.extend(file.map(|f| format!("commons:{f}")));
        asks.extend(match self.osm() {
            true => self.tagged(),
            false => own("wikidata:"),
        });
        asks.into_iter()
            .filter(|key| key.len() <= 512)
            .map(|key| Ask {
                key,
                type_name: self.type_name.clone(),
            })
            .collect()
    }
}

/// What one card may take, before the stored answers are read.
#[derive(Default)]
struct Plan {
    /// Whether the link is stored: its group and its also-on sources give its `also_on`.
    shared: bool,
    /// An image a matched card lends.
    image: Option<String>,
    asks: Vec<Ask>,
    place: Option<Tagged>,
    /// `also_on` rows of the matched cards.
    links: Vec<Value>,
}
impl Plan {
    /// Whether the card takes `row`: an OpenStreetMap object takes its tagged item's only when it
    /// is that item ([`Tagged::is`]).
    fn takes(&self, row: &Stored) -> bool {
        let Some(place) = self
            .place
            .as_ref()
            .filter(|_| row.key.starts_with("wikidata:"))
        else {
            return true;
        };
        let at = row.lat.zip(row.lon).map(|(lat, lon)| Point { lat, lon });
        place.is(&row.keys, at)
    }
}
/// An OpenStreetMap object and its `wikidata` tag's reach.
struct Tagged {
    /// `osm:way/1`.
    object: String,
    /// Whether no other imported place has the tag.
    alone: bool,
    at: Option<Point>,
}
impl Tagged {
    fn of(card: &Held, alone: &HashSet<String>) -> Option<Self> {
        card.osm().then(|| Self {
            object: format!("osm:{}", card.source_id),
            alone: card.item.as_ref().is_some_and(|q| alone.contains(q)),
            at: card.lat.zip(card.lon).map(|(lat, lon)| Point { lat, lon }),
        })
    }
    /// Whether it is the item it is tagged with, which names `objects` and lies `at`: the item
    /// names it back; or names no object, lies within a kilometre of it, and no other place has
    /// the tag. A tag alone is not enough: shops are tagged with their chain, memorials with a
    /// person, and neither lies anywhere.
    fn is(&self, objects: &[String], at: Option<Point>) -> bool {
        if !objects.is_empty() {
            return objects.contains(&self.object);
        }
        let near = |(a, b): (Point, Point)| {
            super::osm::place::metres(&a, &b) <= super::osm::WIKIDATA_METRES
        };
        self.alone && self.at.clone().zip(at).is_some_and(near)
    }
}

/// The plans of `cards`, each with its place in them: those a catalogue that is on holds. The
/// cards of the IDs `unshared` are a catalogue's own, though a link's row may be stored under
/// their ID (someone opened the card, or took back its last tag). Read from Postgres alone.
async fn plans(
    pool: &PgPool,
    config: &Config,
    cards: &[&mut Card],
    unshared: &HashSet<String>,
) -> Result<Vec<(usize, Plan)>> {
    let on = config.catalogues.enabled_names();
    if on.is_empty() || cards.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<&str> = cards.iter().map(|c| c.id.as_str()).collect();
    let stored: HashSet<String> = sqlx::query_scalar("SELECT id FROM resource WHERE id=ANY($1)")
        .bind(&ids)
        .fetch_all(pool)
        .await?
        .into_iter()
        .filter(|id: &String| !unshared.contains(id))
        .collect();
    let wanted: Vec<(i32, &str, &str)> = cards
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.status == "ok"
                && c.occurrence.is_none()
                && match stored.contains(&c.id) {
                    true => {
                        c.image.is_none()
                            && (c.catalogue.is_some()
                                || crate::links::osm::parse_id(&c.uri).is_some())
                    }
                    false => true,
                }
        })
        .map(|(n, c)| (n as i32, c.id.as_str(), c.uri.as_str()))
        .collect();
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    #[derive(sqlx::FromRow)]
    struct Own {
        n: i32,
        #[sqlx(flatten)]
        card: Held,
    }
    // A link built from a card has that one; another (an OpenStreetMap link is built from none) the
    // card whose own link it is.
    let own: Vec<Own> = sqlx::query_as(&format!(
        "SELECT DISTINCT ON (x.n) x.n,{HELD} FROM unnest($1::int[],$2::text[],$3::text[]) x(n,id,uri) \
         LEFT JOIN resource r ON r.id=x.id CROSS JOIN LATERAL ( \
          SELECT b.* FROM catalogue_card b WHERE b.id=r.catalogue_card \
          UNION ALL SELECT o.* FROM catalogue_card o WHERE r.catalogue_card IS NULL AND o.uri=x.uri) c \
         WHERE c.catalogue=ANY($4) ORDER BY x.n,c.id"
    ))
    .bind(wanted.iter().map(|w| w.0).collect::<Vec<_>>())
    .bind(wanted.iter().map(|w| w.1).collect::<Vec<_>>())
    .bind(wanted.iter().map(|w| w.2).collect::<Vec<_>>())
    .bind(&on)
    .fetch_all(pool)
    .await?;
    let own = own.into_iter().map(|Own { n, card }| Wanted {
        n: n as usize,
        shared: stored.contains(&cards[n as usize].id),
        card,
    });
    planned(pool, &on, own.collect()).await
}
/// A catalogue card to plan for: its place in the list, and whether its link is stored.
struct Wanted {
    n: usize,
    shared: bool,
    card: Held,
}
/// The plans of the catalogue cards `own`, of the catalogues `on`.
async fn planned(pool: &PgPool, on: &[&str], own: Vec<Wanted>) -> Result<Vec<(usize, Plan)>> {
    if own.is_empty() {
        return Ok(vec![]);
    }
    // Each imported place's tagged item, when no other imported place is tagged with it.
    let tags: Vec<&str> = own
        .iter()
        .filter(|o| o.card.osm())
        .filter_map(|o| o.card.item.as_deref())
        .collect();
    let alone: HashSet<String> = if tags.is_empty() {
        HashSet::new()
    } else {
        sqlx::query_scalar(
            "SELECT DISTINCT q FROM unnest($1::text[]) q WHERE (SELECT count(*) FROM (SELECT 1 FROM catalogue_card c WHERE c.catalogue='osm' AND c.details#>>'{tags,wikidata}'=q LIMIT 2) s)=1",
        )
        .bind(&tags)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect()
    };
    let mut keys: BTreeSet<String> = own.iter().flat_map(|o| o.card.joins().cloned()).collect();
    keys.extend(own.iter().filter_map(|o| o.card.tagged()));
    let holding = holders_of(pool, on, &keys).await?;
    let mut holders: HashMap<&str, Vec<&Held>> = HashMap::new();
    for card in &holding {
        for key in card.joins() {
            holders.entry(key).or_default().push(card);
        }
    }
    let matched: Vec<Vec<&Held>> = own
        .iter()
        .map(|o| matches(&o.card, &holders, &alone))
        .collect();
    // The matched cards' other keys, asked about too, may be another card's of their catalogue.
    let more: BTreeSet<String> = matched
        .iter()
        .flatten()
        .flat_map(|m| m.joins().cloned())
        .filter(|k| !keys.contains(k))
        .collect();
    let others = holders_of(pool, on, &more).await?;
    let (mut seen, mut doubled) = (HashSet::new(), HashSet::new());
    let cards_read: BTreeMap<i64, &Held> =
        holding.iter().chain(&others).map(|c| (c.id, c)).collect();
    for card in cards_read.values() {
        for key in card.joins() {
            let held = (card.catalogue.clone(), key.clone());
            if !seen.insert(held.clone()) {
                doubled.insert(held);
            }
        }
    }
    let mut plans: Vec<(usize, Plan, Vec<&Held>)> = vec![];
    for (Wanted { n, shared, card }, matched) in own.iter().zip(matched) {
        let mut asks = card.asks(&doubled);
        // Nothing that comes from an OpenStreetMap card goes on another catalogue's.
        let lenders = matched.iter().filter(|m| !m.osm());
        asks.extend(lenders.flat_map(|m| m.asks(&doubled)));
        let mut seen = HashSet::new();
        asks.retain(|a| seen.insert(a.key.clone()));
        asks.truncate(ASKS);
        let image = card
            .image
            .as_deref()
            .and_then(super::artwork)
            .or_else(|| matched.iter().find_map(|m| m.lent()));
        let plan = Plan {
            shared: *shared,
            image,
            asks,
            place: Tagged::of(card, &alone),
            links: vec![],
        };
        plans.push((*n, plan, matched));
    }
    // The stored links of the matched cards: entries with an ID, whose tags show with the card's.
    let listed: Vec<i64> = plans
        .iter()
        .filter(|(_, plan, _)| !plan.shared)
        .flat_map(|(_, _, matched)| matched.iter().map(|m| m.id))
        .collect();
    let links: HashMap<i64, (String, String)> = if listed.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (i64, String, String)>(
            "SELECT c.id,r.id,r.uri FROM catalogue_card c CROSS JOIN LATERAL \
             (SELECT r.id,r.uri FROM resource r WHERE (r.catalogue_card=c.id OR r.uri=c.uri) AND r.status='ok' \
              AND NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.alias_id=r.id) ORDER BY r.id LIMIT 1) r WHERE c.id=ANY($1)",
        )
        .bind(&listed)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(card, id, uri)| (card, (id, uri)))
        .collect()
    };
    Ok(plans
        .into_iter()
        .map(|(n, mut plan, matched)| {
            if !plan.shared {
                let rows = matched.iter().map(|m| match links.get(&m.id) {
                    Some((id, uri)) => json!({"id": id, "uri": uri, "site": m.site}),
                    None => json!({
                        "uri": m.uri, "derived": true, "via": m.catalogue,
                        "site": crate::lookups::site(&m.uri, m.site.as_deref(), super::card_host(&m.uri).as_deref()),
                    }),
                });
                plan.links = rows.collect();
            }
            (n, plan)
        })
        .collect())
}
/// The cards of the catalogues `$1` that hold one of the keys `$2`, at most `$3` a key.
const HOLDERS_OF: &str = "FROM unnest($2::text[]) k CROSS JOIN LATERAL ( \
     SELECT h.* FROM (SELECT * FROM catalogue_card x WHERE x.keys@>ARRAY[k] OFFSET 0) h \
     WHERE h.catalogue=ANY($1) LIMIT $3) c ORDER BY c.id";
/// A transaction that reads each key through the keys' index: for a page's keys Postgres would
/// otherwise read the whole table (it has no statistics on keys only one card holds).
async fn key_reads(pool: &PgPool) -> Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('max_parallel_workers_per_gather','0',true),set_config('enable_indexscan','off',true),set_config('enable_seqscan','off',true)")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
/// The cards that hold one of `keys`, at most [`HOLDERS`] a key.
async fn holders_of(pool: &PgPool, on: &[&str], keys: &BTreeSet<String>) -> Result<Vec<Held>> {
    if keys.is_empty() {
        return Ok(vec![]);
    }
    let mut tx = key_reads(pool).await?;
    let cards = sqlx::query_as(&format!("SELECT DISTINCT ON (c.id) {HELD} {HOLDERS_OF}"))
        .bind(on)
        .bind(keys.iter().collect::<Vec<_>>())
        .bind(HOLDERS)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(cards)
}
/// The cards of other catalogues that are the same thing as `card`: those that hold one of its
/// keys, where the key names one card in each catalogue; none of a catalogue two of whose cards
/// match by different keys. An OpenStreetMap card also matches the item it is tagged with, when it
/// is that item ([`Tagged::is`]; `alone`: the tags only one imported place has).
fn matches<'a>(
    card: &Held,
    holders: &HashMap<&str, Vec<&'a Held>>,
    alone: &HashSet<String>,
) -> Vec<&'a Held> {
    let mut found: BTreeMap<&str, BTreeMap<i64, &'a Held>> = BTreeMap::new();
    for key in card.joins() {
        let others: Vec<&'a Held> = holders
            .get(key.as_str())
            .into_iter()
            .flatten()
            .copied()
            .filter(|h| h.id != card.id)
            .collect();
        let mut catalogues = HashSet::from([card.catalogue.as_str()]);
        if others.iter().all(|h| catalogues.insert(&h.catalogue)) {
            for other in others {
                found
                    .entry(&other.catalogue)
                    .or_default()
                    .insert(other.id, other);
            }
        }
    }
    if let Some((key, place)) = card.tagged().zip(Tagged::of(card, alone)) {
        let items: Vec<&'a Held> = holders
            .get(key.as_str())
            .into_iter()
            .flatten()
            .copied()
            .filter(|h| h.catalogue == Catalogue::Wikidata.name())
            .collect();
        if let [item] = items.as_slice() {
            let at = item.lat.zip(item.lon).map(|(lat, lon)| Point { lat, lon });
            if place.is(&item.objects(), at) {
                found
                    .entry(&item.catalogue)
                    .or_default()
                    .insert(item.id, item);
            }
        }
    }
    found
        .into_values()
        .filter(|cards| cards.len() == 1)
        .flat_map(BTreeMap::into_values)
        .collect()
}
/// The stored answers `plans` ask for.
async fn stored(
    pool: &PgPool,
    plans: impl Iterator<Item = &Plan>,
) -> Result<HashMap<String, Stored>> {
    let keys: BTreeSet<&str> = plans
        .flat_map(|p| p.asks.iter().map(|a| a.key.as_str()))
        .collect();
    if keys.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<Stored> = sqlx::query_as(
        "SELECT key,CASE WHEN expires_at<=now() THEN NULL ELSE image END AS image,image_credit,links,keys,ST_X(point) AS lon,ST_Y(point) AS lat,retry_at<=now() AS due FROM catalogue_enrichment WHERE key=ANY($1)",
    )
    .bind(keys.into_iter().collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.key.clone(), r)).collect())
}
/// Put on `card` what `plan` and the answers `rows` give it, at most `cap` links in all.
fn apply(
    card: &mut Card,
    plan: &Plan,
    rows: &HashMap<String, Stored>,
    config: &Config,
    cap: usize,
) {
    let rows: Vec<&Stored> = plan
        .asks
        .iter()
        .filter_map(|a| rows.get(&a.key))
        .filter(|row| plan.takes(row))
        .collect();
    if card.image.is_none() {
        let own = plan.image.clone().map(|image| (image, None));
        if let Some((image, credit)) = own.or_else(|| rows.iter().find_map(|r| r.image(config))) {
            card.image = Some(image);
            card.credits.retain(|c| c.field != CreditField::Image);
            card.credits.extend(credit);
            card.credits.sort_by_key(|c| c.field);
        }
    }
    if plan.shared {
        return;
    }
    let mut links = plan.links.clone();
    for link in rows
        .iter()
        .filter_map(|r| Vec::<Link>::deserialize(&r.links).ok())
        .flatten()
    {
        links.push(json!({
            "uri": link.uri, "site": link.site, "via": link.via, "kind": link.kind, "derived": true,
        }));
    }
    let site = |e: &AlsoOn| e.site.as_ref().map(|s| s.to_lowercase());
    // One derived link a service, none of the card's own, as on any card.
    for entry in api::also_on_entries(&Value::Array(links), Some(&card.uri)) {
        let known = entry.uri == card.uri
            || card.also_on.iter().any(|e| {
                e.uri == entry.uri || (entry.derived && e.site.is_some() && site(e) == site(&entry))
            });
        if !known && card.also_on.len() < cap {
            card.also_on.push(entry);
        }
    }
}

/// `cards` with what is stored for them, asking no other service: a search's page or a lookup's
/// cards, each with at most `cap` links. The cards left without an image that a database can still
/// be asked about are named to `reader`'s background fill. `unshared`: the IDs of those read from
/// their catalogue, not from a stored link. When Postgres fails, the cards stay as they are:
/// whether it did not.
pub async fn show(
    pool: &PgPool,
    config: &Config,
    reader: Option<&Reader>,
    cards: &mut [&mut Card],
    unshared: &HashSet<String>,
    cap: usize,
) -> bool {
    let shown = show_stored(pool, config, reader, cards, unshared, cap).await;
    if let Err(error) = &shown {
        unshown(error);
    }
    shown.is_ok()
}
fn unshown(error: &anyhow::Error) {
    tracing::warn!(
        kind = crate::resolver::error_class(error),
        "catalogue cards are shown without their images and links"
    );
}
async fn show_stored(
    pool: &PgPool,
    config: &Config,
    reader: Option<&Reader>,
    cards: &mut [&mut Card],
    unshared: &HashSet<String>,
    cap: usize,
) -> Result<()> {
    let plans = plans(pool, config, cards, unshared).await?;
    let rows = stored(pool, plans.iter().map(|(_, p)| p)).await?;
    for (n, plan) in plans {
        let card = &mut *cards[n];
        apply(card, &plan, &rows, config, cap);
        if let Some(reader) = reader.filter(|_| card.image.is_none()) {
            if !due(&plan, &rows, config, true).0.is_empty() {
                reader.shown.push(&card.id, plan);
            }
        }
    }
    Ok(())
}
/// A card someone opens: [`show`], and with a `reader` what was never asked about it, or was too
/// long ago, is asked now. Only first answers are waited for, for `limits.catalogue_image_wait_ms`
/// at most; a later read shows the rest.
pub async fn open(
    pool: &PgPool,
    config: &Config,
    reader: Option<&Reader>,
    card: &mut Card,
    cap: usize,
) {
    if let Err(error) = open_asking(pool, config, reader, card, cap).await {
        unshown(&error);
    }
}
async fn open_asking(
    pool: &PgPool,
    config: &Config,
    reader: Option<&Reader>,
    card: &mut Card,
    cap: usize,
) -> Result<()> {
    let plans = plans(pool, config, &[&mut *card], &HashSet::new()).await?;
    let Some((_, plan)) = plans.into_iter().next() else {
        return Ok(());
    };
    let mut rows = stored(pool, std::iter::once(&plan)).await?;
    if let Some(reader) = reader {
        let imageless = card.image.is_none() && plan.image.is_none();
        let (due, unknown) = due(&plan, &rows, config, imageless);
        if !due.is_empty() {
            let wait = unknown.then_some(config.api.catalogue_image_wait_ms);
            reader.read(pool, due, imageless, !plan.shared, wait).await;
            if wait.is_some() {
                rows = stored(pool, std::iter::once(&plan)).await?;
            }
        }
    }
    apply(card, &plan, &rows, config, cap);
    Ok(())
}
/// The questions to ask now, and whether one of them was never answered: those up to the first
/// answer that shows an image (while the card has none), and a card's Wikidata item, whose links
/// a card nobody shared shows.
fn due(
    plan: &Plan,
    rows: &HashMap<String, Stored>,
    config: &Config,
    imageless: bool,
) -> (Vec<Ask>, bool) {
    let (mut open, mut unknown, mut asks) = (imageless, false, vec![]);
    for ask in &plan.asks {
        let row = rows.get(&ask.key);
        if (open || links_wanted(ask, plan.shared)) && row.is_none_or(|r| r.due) {
            // No source here answers about films.
            if ask.key.starts_with("imdb:") && fillers(config).next().is_none() {
                continue;
            }
            unknown |= row.is_none();
            asks.push(ask.clone());
        }
        open &= !row.is_some_and(|r| plan.takes(r) && r.image(config).is_some());
    }
    (asks, unknown)
}
fn links_wanted(ask: &Ask, shared: bool) -> bool {
    !shared && ask.key.starts_with("wikidata:")
}

/// Asks the open databases about the cards people open: through the daemon's egress, each
/// identifier once at a time, `limits.catalogue_image_reads` identifiers at once.
#[derive(Clone)]
pub struct Reader {
    cx: also_on::Context,
    turns: Arc<Semaphore>,
    flights: Flights,
    /// The cards searches and lookups showed without an image, for the background fill.
    shown: Arc<fill::Shown>,
}
/// The identifiers being asked about, each with a receiver that wakes when its flight ends.
type Flights = Arc<Mutex<HashMap<String, watch::Receiver<()>>>>;
/// An identifier's flight: it leaves the list and wakes who waits when it is dropped, however its
/// read ended.
struct Flight {
    flights: Flights,
    key: String,
    _done: watch::Sender<()>,
}
impl Drop for Flight {
    fn drop(&mut self) {
        let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        flights.remove(&self.key);
    }
}
impl Reader {
    pub fn new(egress: Egress, config: &Config) -> Self {
        Self {
            turns: Arc::new(Semaphore::new(config.api.catalogue_image_reads)),
            cx: also_on::Context {
                egress,
                config: Arc::new(config.clone()),
            },
            flights: Arc::default(),
            shown: Arc::default(),
        }
    }
    /// Whether an opened card's identifiers are being asked about.
    fn asking(&self) -> bool {
        self.turns.available_permits() < self.cx.config.api.catalogue_image_reads
    }
    /// Take the flight of `key`, or the receiver of the one under way.
    fn flight(&self, key: &str) -> Result<Flight, watch::Receiver<()>> {
        let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(other) = flights.get(key) {
            return Err(other.clone());
        }
        let (done, wake) = watch::channel(());
        flights.insert(key.to_owned(), wake);
        Ok(Flight {
            flights: self.flights.clone(),
            key: key.to_owned(),
            _done: done,
        })
    }
    /// Ask `asks` in a task of its own, in order: until one gives an image (none is wanted
    /// without `image`), and a Wikidata item with `links` in any case. Waits for them `wait` ms at
    /// most. With no turn free nothing more is asked: the next read of the card does.
    async fn read(
        &self,
        pool: &PgPool,
        asks: Vec<Ask>,
        image: bool,
        links: bool,
        wait: Option<u64>,
    ) {
        let (reader, pool) = (self.clone(), pool.clone());
        let task = tokio::spawn(async move {
            let reads = async {
                let mut open = image;
                for ask in asks {
                    if open || links_wanted(&ask, !links) {
                        let Some(found) = reader.once(&pool, &ask).await? else {
                            break;
                        };
                        open &= !found;
                    }
                }
                anyhow::Ok(())
            };
            // Out of time: what was not answered yet is asked when the card is opened again.
            if let Ok(Err(error)) = tokio::time::timeout(READS_LIMIT, reads).await {
                tracing::warn!(
                    kind = crate::resolver::error_class(&error),
                    "a catalogue card's image was not stored; it is asked again"
                );
            }
        });
        if let Some(ms) = wait {
            let _ = tokio::time::timeout(Duration::from_millis(ms), task).await;
        }
    }
    /// Ask about one identifier, or wait for the flight that does, which takes no turn. Whether it
    /// has an image now; `None` with no turn free.
    async fn once(&self, pool: &PgPool, ask: &Ask) -> Result<Option<bool>> {
        let fresh = || {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM catalogue_enrichment WHERE key=$1 AND retry_at>now())",
            )
            .bind(&ask.key)
            .fetch_one(pool)
        };
        loop {
            match self.flight(&ask.key) {
                Err(mut other) => {
                    // Ends when the flight drops its sender.
                    while other.changed().await.is_ok() {}
                    // The fill's may end with no answer (its request was too much, or the service
                    // busy): then this read asks.
                    if fresh().await? {
                        break;
                    }
                }
                Ok(_flight) => {
                    let Ok(_turn) = self.turns.try_acquire() else {
                        return Ok(None);
                    };
                    // Another card's read may have stored it since this one was planned.
                    if !fresh().await? {
                        let answer = self.ask(ask).await;
                        keep(&mut *pool.acquire().await?, &ask.key, &answer).await?;
                    }
                    break;
                }
            }
        }
        Ok(Some(
            sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM catalogue_enrichment WHERE key=$1 AND image IS NOT NULL AND (expires_at IS NULL OR expires_at>now()))",
            )
            .bind(&ask.key)
            .fetch_one(pool)
            .await?,
        ))
    }
    async fn ask(&self, ask: &Ask) -> Result<Answer> {
        let Some((kind, value)) = ask.key.split_once(':') else {
            return Ok(Answer::default());
        };
        match kind {
            "commons" => self.commons(value).await,
            "wikidata" => self.item(value).await,
            "isbn" => self.edition(books::Book::Isbn(value.to_owned())).await,
            "openlibrary" => match value.split_once(':') {
                Some(("edition", id)) => self.edition(books::Book::Edition(id.to_owned())).await,
                Some(("work", id)) => self.work(id).await,
                Some(("openalex", id)) => self.openalex_book(id).await,
                _ => Ok(Answer::default()),
            },
            "mb" => self.cover(value).await,
            "podcast" => self.podcast(value).await,
            "imdb" => self.film(ask, value).await,
            _ => Ok(Answer::default()),
        }
    }
    async fn json(&self, url: &str) -> Result<Fetched> {
        self.fetch(url, &FetchOptions::json()).await
    }
    async fn fetch(&self, url: &str, options: &FetchOptions) -> Result<Fetched> {
        let egress = &self.cx.egress;
        let fetched = egress
            .discover(url, options, egress.config().discovery_secs)
            .await?;
        crate::resolver::busy(&fetched, "catalogue_image_busy")?;
        Ok(fetched)
    }
    /// A Commons file, when its licence is free, with its credit.
    async fn commons(&self, file: &str) -> Result<Answer> {
        let width = self.cx.config.web.music_image_width;
        file_answer(wikimedia::credited_image(&self.cx.egress, file, width, CARD).await)
    }
    /// A Wikidata item: its image, its pages and the OpenStreetMap objects it names.
    async fn item(&self, qid: &str) -> Result<Answer> {
        let Some((raw, item)) = crate::lookups::item(&self.cx, qid).await? else {
            return Ok(Answer::default());
        };
        let read = match item_file(&raw) {
            Some(file) => self.commons(&file).await,
            None => Ok(Answer::default()),
        };
        Ok(item_answer(&raw, &item, read))
    }
    /// An edition on Open Library: its cover and its pages.
    async fn edition(&self, book: books::Book) -> Result<Answer> {
        let fetched = self.json(&books::edition_request(&book)).await?;
        edition_answer(&book, fetched.status, &fetched.body)
    }
    /// A work on Open Library: its cover and its page.
    async fn work(&self, id: &str) -> Result<Answer> {
        let fetched = self.json(&books::work_request(id)).await?;
        work_answer(id, fetched.status, &fetched.body)
    }
    /// A book in OpenAlex: its record there names its ISBNs (the snapshot's files name none), and
    /// the first of those editions with a cover on Open Library gives its cover and pages.
    async fn openalex_book(&self, id: &str) -> Result<Answer> {
        let url = papers::openalex_isbns_request(id, &self.cx.config.http.contact);
        let fetched = self.json(&url).await?;
        let isbns = papers::openalex_isbns(fetched.status, &fetched.body, id)?;
        if isbns.is_empty() {
            return Ok(Answer::default());
        }
        let fetched = self.json(&books::isbns_request(&isbns)).await?;
        anyhow::ensure!(fetched.status == 200, "status {}", fetched.status);
        let read = editions(&isbns, &serde_json::from_slice(&fetched.body)?)?;
        // An edition whose record can't be read does not hide the others.
        let mut read: Vec<Answer> = read.into_iter().filter_map(|(_, a)| a.ok()).collect();
        let best = read.iter().position(|a| a.image.is_some());
        let best = best.or_else(|| read.iter().position(|a| !a.links.is_empty()));
        Ok(best.map(|n| read.swap_remove(n)).unwrap_or_default())
    }
    /// The front cover of a release group or a release (`release-group:<mbid>`).
    async fn cover(&self, entity: &str) -> Result<Answer> {
        let Some((kind, mbid)) = entity
            .split_once(':')
            .and_then(|(kind, mbid)| Some((MbKind::parse(kind)?, mbid)))
        else {
            return Ok(Answer::default());
        };
        let front = cover_art::front(&self.cx.egress, kind, mbid).await?;
        Ok(Answer {
            image: front.and_then(|front| {
                let credit = Credit {
                    field: CreditField::Image,
                    provider: CreditProvider::CoverArtArchive,
                    source_url: format!(
                        "https://musicbrainz.org/release/{}/cover-art",
                        front.release
                    ),
                    author: None,
                    license: String::new(),
                    license_url: None,
                    lang: None,
                    excerpted: false,
                    modified: false,
                    subject: None,
                };
                Some((front.image, Some(credit.bounded()?)))
            }),
            ..Default::default()
        })
    }
    /// A show's artwork and page in Apple's lookup.
    async fn podcast(&self, value: &str) -> Result<Answer> {
        let Some(show) = apple_show(value) else {
            return Ok(Answer::default());
        };
        let url = podcasts::show_request(show, &self.cx.config.also_on.apple_storefront);
        let fetched = self.fetch(&url, &also_on::itunes_api::options()).await?;
        show_answer(show, fetched.status, &fetched.body)
    }
    /// A film's or series' poster, from the also-on source that fills such cards.
    async fn film(&self, ask: &Ask, title: &str) -> Result<Answer> {
        let (id, uri, _) = model::identity(&format!("https://www.imdb.com/title/{title}/"))?;
        let mut doc = ResourceMeta::new(&uri, super::join::SOURCE, 0);
        doc.set_type(&ask.type_name);
        doc.status = model::Status::Ok;
        let subject = also_on::Subject {
            id,
            uri,
            status: "ok".into(),
            type_name: Some(doc.type_name.clone()),
            doc: Some(doc.clone()),
            keys: vec![(ask.key.clone(), super::join::KEY_SOURCE.into())],
            first_seen_at: None,
            candidates: vec![],
        };
        for (source, provider) in fillers(&self.cx.config) {
            if !source.applies(&subject) {
                continue;
            }
            let found = source.lookup(&self.cx, &subject).await?;
            let mut filled = doc.clone();
            source.fill_card(&found.facts, &mut filled);
            let credit = filled
                .credits
                .into_iter()
                .find(|c| c.field == CreditField::Image && c.provider == provider);
            if let (Some(image), Some(credit)) = (filled.image, credit) {
                return Ok(Answer {
                    image: Some((image, Some(credit))),
                    ..Default::default()
                });
            }
        }
        Ok(Answer::default())
    }
}
/// The card's name in Commons' logs.
const CARD: &str = "catalogue card";
fn file_answer(found: Found) -> Result<Answer> {
    match found {
        Found::Value(image, credit) => Ok(Answer {
            image: Some((image, Some(credit))),
            ..Default::default()
        }),
        Found::Missing => Ok(Answer::default()),
        Found::Unread => anyhow::bail!("Commons did not answer"),
    }
}
/// The Commons file of a Wikidata item's image (P18).
fn item_file(raw: &Value) -> Option<String> {
    crate::hubs::wikidata::best(&raw["claims"]["P18"])
        .into_iter()
        .find_map(|s| s["datavalue"]["value"].as_str())
        .and_then(wikimedia::file_name)
}
/// What a Wikidata item says, with the answer `read` about its image's file.
fn item_answer(raw: &Value, item: &crate::hubs::wikidata::Item, read: Result<Answer>) -> Answer {
    use crate::lookups::wikidata::{links, APP, GAME, PLACE};
    let none = crate::wikipedia::Article {
        lang: String::new(),
        title: String::new(),
        canonical: String::new(),
    };
    // Its own page and encyclopedias, then its pages by its identifiers, one a service.
    let mut found: Vec<Link> = vec![];
    for table in [PLACE, APP, GAME] {
        found.extend(links(raw, table).into_iter().map(|l| Link {
            uri: l.uri,
            site: l.site,
            via: "wikidata".into(),
            kind: None,
        }));
    }
    for table in [
        books::WIKIDATA,
        podcasts::WIKIDATA,
        also_on::films::WIKIDATA,
    ] {
        found.extend(kept(also_on::media::links(item, table)));
    }
    let mut pages = kept(crate::wikipedia::article_found(item, &none).links);
    pages.truncate(LINKS / 2);
    pages.extend(found);
    Answer {
        partial: read.is_err(),
        image: read.unwrap_or_default().image,
        links: pages,
        keys: crate::lookups::places::objects(raw)
            .into_iter()
            .map(|o| format!("osm:{o}"))
            .collect(),
        point: super::wikidata::entity::point(raw),
    }
}
/// An Open Library edition's record: its cover and its pages.
fn edition_answer(book: &books::Book, status: u16, body: &[u8]) -> Result<Answer> {
    let Some(edition) = books::parse_edition(status, body, book)? else {
        return Ok(Answer::default());
    };
    let isbn = match book {
        books::Book::Isbn(isbn) => Some(isbn.as_str()),
        _ => None,
    };
    Ok(Answer {
        image: book_cover(body),
        links: kept(books::found(&edition, isbn).links),
        ..Default::default()
    })
}
/// The editions of `isbns` in Open Library's answer about them all (`books::isbns_request`).
fn editions(isbns: &[String], answer: &Value) -> Result<Vec<(String, Result<Answer>)>> {
    anyhow::ensure!(answer.is_object(), "no editions");
    let read = isbns.iter().map(|isbn| {
        let record = &answer[format!("ISBN:{isbn}")]["details"];
        let read = one(record, |status, body| {
            edition_answer(&books::Book::Isbn(isbn.clone()), status, body)
        });
        (isbn.clone(), read)
    });
    Ok(read.collect())
}
/// `read` of one record of an answer about many, as its own request's answer: 404 without it.
fn one(record: &Value, read: impl FnOnce(u16, &[u8]) -> Result<Answer>) -> Result<Answer> {
    match record {
        Value::Null => read(404, b""),
        record => read(200, &serde_json::to_vec(record)?),
    }
}
/// An Open Library work's record: its cover and its page.
fn work_answer(id: &str, status: u16, body: &[u8]) -> Result<Answer> {
    if books::parse_work(status, body, id)? != books::WorkRecord::Work {
        return Ok(Answer::default());
    }
    Ok(Answer {
        image: book_cover(body),
        links: vec![Link {
            uri: format!("https://openlibrary.org/works/{id}"),
            site: "Open Library".into(),
            via: "openlibrary".into(),
            kind: Some("work".into()),
        }],
        ..Default::default()
    })
}
/// The Apple ID of a podcast's key, without its `podcast:`.
fn apple_show(value: &str) -> Option<u64> {
    value.strip_prefix("apple:")?.parse().ok()
}
/// Apple's lookup of the one show `show`: its artwork and its page.
fn show_answer(show: u64, status: u16, body: &[u8]) -> Result<Answer> {
    // The one show asked for, or none.
    if podcasts::parse_show(status, body, show)?.is_none() {
        return Ok(Answer::default());
    }
    let answer: Value = serde_json::from_slice(body)?;
    let one = &answer["results"][0];
    Ok(Answer {
        image: one["artworkUrl600"].as_str().map(|u| (u.to_owned(), None)),
        links: one["collectionViewUrl"]
            .as_str()
            .map(|uri| Link {
                uri: uri.to_owned(),
                site: "Apple Podcasts".into(),
                via: "itunes".into(),
                kind: None,
            })
            .into_iter()
            .collect(),
        ..Default::default()
    })
}
/// An Open Library record's first cover, 500 pixels at most.
fn book_cover(body: &[u8]) -> Option<(String, Option<Credit>)> {
    let record: Value = serde_json::from_slice(body).ok()?;
    let id = record["covers"]
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .find(|id| *id > 0)?;
    Some((
        format!("https://covers.openlibrary.org/b/id/{id}-L.jpg"),
        None,
    ))
}
/// An also-on source's exact links, as they are stored.
fn kept(links: Vec<also_on::Link>) -> Vec<Link> {
    links
        .into_iter()
        .filter(|l| l.kind.as_deref() != Some(also_on::MAYBE))
        .map(|l| Link {
            uri: l.uri,
            site: l.site,
            via: l.via,
            kind: l.kind,
        })
        .collect()
}

/// Store what asking about `key` gave: the answer ([`save`]), or that there was none ([`failed`]).
async fn keep(db: &mut PgConnection, key: &str, answer: &Result<Answer>) -> Result<()> {
    let kind = key.split(':').next().unwrap_or_default();
    match answer {
        Ok(answer) => {
            let result = if answer.image.is_some() {
                "image"
            } else {
                "none"
            };
            crate::telemetry::catalogue_image_answer(kind, result);
            save(db, key, answer).await
        }
        Err(error) => {
            tracing::debug!(
                key,
                kind = crate::resolver::error_class(error),
                "an open database did not answer about a catalogue card"
            );
            crate::telemetry::catalogue_image_answer(kind, "failed");
            failed(db, key, paced(error)).await
        }
    }
}
/// How long until the asked host's next turn here, when that is why nothing was asked.
fn paced(error: &anyhow::Error) -> Option<u64> {
    error
        .downcast_ref::<crate::resolver::RetryLater>()
        .filter(|r| r.class == "rate_limited")
        .map(|r| r.seconds)
}
/// Store an answer: kept [`KEEP_DAYS`] with an image, [`KEEP_MISSING_DAYS`] without, an hour when
/// a part of it went unread. `expires_at`: when its row is deleted, never for an image without a
/// limit.
async fn save(db: &mut PgConnection, key: &str, answer: &Answer) -> Result<()> {
    let (image, credit) = match &answer.image {
        Some((image, credit)) => (image_url(image), credit.as_ref()),
        None => (None, None),
    };
    let credit = credit
        .filter(|_| image.is_some())
        .map(serde_json::to_value)
        .transpose()?;
    let links: Vec<&Link> = answer
        .links
        .iter()
        .filter(|l| {
            l.uri.len() <= 2048
                && crate::sources::web_url(&l.uri).is_some()
                && !crate::capability::contains_credential(&l.uri)
        })
        .take(LINKS)
        .collect();
    let keep = match (answer.partial, &image) {
        (true, _) => 3600,
        (false, Some(_)) => KEEP_DAYS * 86400,
        (false, None) => KEEP_MISSING_DAYS * 86400,
    };
    let limited = answer.image.as_ref().and_then(|(_, c)| c.as_ref());
    let expires = match &image {
        None => Some(KEEP_MISSING_DAYS + FORGET_DAYS),
        Some(_) => limited
            .is_some_and(|c| c.provider.from_facts())
            .then_some(KEEP_LIMITED_DAYS),
    };
    // While a part went unread, the image read before stays.
    sqlx::query(
        "INSERT INTO catalogue_enrichment AS e(key,image,image_credit,links,keys,point,retry_at,expires_at) \
         VALUES($1,$2,$3,$4,$5,ST_SetSRID(ST_MakePoint($6,$7),4326),now()+make_interval(secs=>$8),now()+make_interval(days=>$9)) \
         ON CONFLICT (key) DO UPDATE SET image=CASE WHEN $10 THEN coalesce(excluded.image,e.image) ELSE excluded.image END, \
         image_credit=CASE WHEN $10 AND excluded.image IS NULL THEN e.image_credit ELSE excluded.image_credit END, \
         expires_at=CASE WHEN $10 AND excluded.image IS NULL AND e.image IS NOT NULL THEN e.expires_at ELSE excluded.expires_at END, \
         links=excluded.links,keys=excluded.keys,point=excluded.point,failures=0,retry_at=excluded.retry_at",
    )
    .bind(key)
    .bind(&image)
    .bind(&credit)
    .bind(serde_json::to_value(links)?)
    .bind(&answer.keys)
    .bind(answer.point.as_ref().map(|p| p.lon))
    .bind(answer.point.as_ref().map(|p| p.lat))
    .bind(f64::from(keep))
    .bind(expires)
    .bind(answer.partial)
    .execute(db)
    .await?;
    Ok(())
}
/// A database did not answer: what it said before stays, and it is asked again after a wait that
/// doubles with each failure, to a day; after `paced` seconds when its host's turn was too far
/// away, which is no failure of it.
async fn failed(db: &mut PgConnection, key: &str, paced: Option<u64>) -> Result<()> {
    sqlx::query(
        "INSERT INTO catalogue_enrichment AS e(key,failures,retry_at,expires_at) VALUES($1,$4,now()+make_interval(secs=>$2),now()+make_interval(days=>$3)) \
         ON CONFLICT (key) DO UPDATE SET failures=e.failures+$4,retry_at=now()+make_interval(secs=>CASE WHEN $4=0 THEN $2 ELSE least(86400,$2*power(2,least(e.failures,12))) END)",
    )
    .bind(key)
    .bind(paced.map_or(f64::from(RETRY_SECS), |s| s.clamp(1, 86_400) as f64))
    .bind(FORGET_DAYS)
    .bind(i32::from(paced.is_none()))
    .execute(db)
    .await?;
    Ok(())
}
/// Delete the answers past their time (`expires_at`). The rows deleted.
pub async fn prune(pool: &PgPool) -> Result<u64> {
    Ok(
        sqlx::query("DELETE FROM catalogue_enrichment WHERE expires_at<=now()")
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page's keys are read through the keys' index, however many they are.
    #[sqlx::test(migrations = "../../migrations")]
    async fn many_keys_never_read_the_whole_catalogue(pool: PgPool) {
        sqlx::query("INSERT INTO catalogue_card(catalogue,source,source_id,uri,type,name,keys,fame,content_hash,seen_generation) SELECT 'wikidata','wikidata','Q'||n,'https://example.org/'||n,'Thing','Thing',ARRAY['wikidata:Q'||n],0,decode(repeat('00',32),'hex'),1 FROM generate_series(1,5000) n")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("ANALYZE catalogue_card")
            .execute(&pool)
            .await
            .unwrap();
        let keys: Vec<String> = (1..=500).map(|n| format!("wikidata:Q{n}")).collect();
        let mut tx = key_reads(&pool).await.unwrap();
        let plan: Vec<String> = sqlx::query_scalar(&format!(
            "EXPLAIN SELECT DISTINCT ON (c.id) {HELD} {HOLDERS_OF}"
        ))
        .bind(["wikidata"])
        .bind(&keys)
        .bind(HOLDERS)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        let plan = plan.join("\n");
        assert!(plan.contains("catalogue_card_keys_idx"), "{plan}");
        assert!(!plan.contains("Seq Scan"), "{plan}");
        drop(tx);
        let held = holders_of(&pool, &["wikidata"], &keys.into_iter().collect()).await;
        assert_eq!(held.unwrap().len(), 500);
    }
}
