//! "Also on": the same thing on other services, as a hint on each card (`Card::also_on`).
//!
//! A [`Source`] reads one resource and returns [`Found`]: exact join keys it vouches for (two
//! resources with the same key join a group) and derived links (the same thing on a service
//! nobody tagged). The worker ([`run`]) runs every enabled source that applies to a resource
//! after a save that changed it and again when the shortest source lifetime has passed; each
//! run replaces that source's rows for the resource ([`record`]). Derived links are never
//! fetched, never counted as references and never ranked; the card lists them after the tagged
//! members of its group (`also_on()` in the schema).
//!
//! A source is a struct implementing [`Source`], listed in [`registry`]. Its requests go
//! through [`Egress`] (the per-host budgets apply), and a page's own claims (`sameAs`, an ISRC
//! in its text) are never keys: a key comes from the service that owns the identifier, or from
//! an exact hub lookup (MusicBrainz, Wikidata).
use crate::{config::Config, model::ResourceMeta, resolver::egress::Egress};

pub mod books;
pub mod client_credentials;
pub mod deezer;
pub mod deezer_api;
pub mod editions;
pub mod films;
pub mod itunes;
pub mod itunes_api;
pub mod itunes_song;
pub mod media;
pub mod musicbrainz;
pub mod musicbrainz_containment;
pub mod musicbrainz_entity;
pub mod own_ids;
pub mod performers;
pub mod podcasts;
pub mod product_keys;
pub mod service;
pub mod spotify;
pub mod spotify_api;
pub mod spotify_isrc;
pub mod tidal;
pub mod tidal_api;
pub mod tidal_isrc;
pub mod tmdb;
pub mod wikidata;
pub mod wikidata_ids;
pub mod wikidata_item;
pub mod wikipedia;
pub mod youtube_match;
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::{FutureExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::watch;

/// `[also_on]`: the switch, whether derived links are kept, and per-source switches.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlsoOnConfig {
    pub enabled: bool,
    /// Keep the derived links sources find (off: keys only, so groups still form).
    pub derive_links: bool,
    /// `[also_on.sources.<id>] enabled = false` turns one source off; the IDs are
    /// [`registry`]'s.
    pub sources: BTreeMap<String, SourceOptions>,
    /// The iTunes storefront (country) the album and book lookups ask, `us` by default. Apple
    /// Music links carry no storefront (`music::parse`).
    pub apple_storefront: String,
    /// Read the public page of a Spotify track a card may show for the album it is on
    /// (`editions`), where Spotify's Web API does not answer for it: on by default.
    pub spotify_pages: bool,
    #[serde(skip)]
    pub links_per_source: usize,
    #[serde(skip)]
    pub keys_per_source: usize,
    #[serde(skip)]
    pub facts_per_source: usize,
    #[serde(skip)]
    pub concurrency: usize,
    #[serde(skip)]
    pub retry_secs: u64,
    /// How long a refusal of the operator's credentials is held (`client_credentials`).
    #[serde(skip)]
    pub refusal_hold_secs: u64,
    /// The largest YouTube watch page `youtube_match` reads.
    #[serde(skip)]
    pub watch_page_bytes: usize,
    /// The expired keys, links or facts [`prune`] deletes in one transaction, oldest expiry first.
    #[serde(skip)]
    pub prune_batch: i64,
}
impl Default for AlsoOnConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            derive_links: true,
            sources: BTreeMap::new(),
            apple_storefront: "us".into(),
            spotify_pages: true,
            links_per_source: 32,
            keys_per_source: 16,
            facts_per_source: 32,
            concurrency: 2,
            retry_secs: 300,
            refusal_hold_secs: 300,
            watch_page_bytes: 3 * 1024 * 1024,
            prune_batch: 1000,
        }
    }
}
impl AlsoOnConfig {
    pub fn source_enabled(&self, source: &dyn Source) -> bool {
        self.enabled && self.source_on(source)
    }
    /// Whether the operator has the source on (`[also_on.sources.<id>] enabled`, on when
    /// unset), whether or not the worker runs (`[also_on] enabled`).
    pub fn source_on(&self, source: &dyn Source) -> bool {
        self.sources
            .get(source.id())
            .and_then(|s| s.enabled)
            .unwrap_or(true)
    }
    /// The MusicBrainz web service: `[also_on.sources.musicbrainz] base_url`, or the public one.
    pub fn musicbrainz_base(&self) -> &str {
        self.sources
            .get("musicbrainz")
            .and_then(|s| s.base_url.as_deref())
            .unwrap_or(crate::hubs::musicbrainz::BASE)
    }
}
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceOptions {
    pub enabled: Option<bool>,
    /// The web service a hub source asks (`musicbrainz` only: a mirror's `…/ws/2`).
    pub base_url: Option<String>,
    /// A service's personal token, for a source that takes one (`Credentials::token`); never
    /// shown or logged.
    pub token: Option<crate::event::adapters::SecretKey>,
    /// An app's consumer key and secret, for a source that takes them
    /// (`Credentials::app_key_variables`); never shown or logged.
    pub key: Option<crate::event::adapters::SecretKey>,
    pub secret: Option<crate::event::adapters::SecretKey>,
}

/// One resource as a source sees it.
#[derive(Clone, Debug)]
pub struct Subject {
    pub id: String,
    pub uri: String,
    /// `ok`, `missing`, `unreachable`, … (a source for gone pages reads the others).
    pub status: String,
    /// The schema.org type, if resolved.
    pub type_name: Option<String>,
    /// The stored document, if resolved.
    pub doc: Option<ResourceMeta>,
    /// The keys other sources found for this resource (so a source can start from a hub's
    /// MBID or Q-id), with the source that found each.
    pub keys: Vec<(String, String)>,
    /// When the resource was first referenced (for an archived copy closest to that time).
    pub first_seen_at: Option<DateTime<Utc>>,
    /// The links the same thing has elsewhere, as its card may show them: those the sources before
    /// in this run (and their earlier runs) derived for it and for the other members of its group,
    /// and those members' own links; at most [`CANDIDATES`]. Loaded only for a source that reads
    /// them ([`Source::reads_candidates`], `editions`), just before it runs.
    pub candidates: Vec<String>,
}
/// At most this many links a [`Subject`] carries as candidates.
pub const CANDIDATES: i64 = 256;
impl Subject {
    /// The keys in one namespace (`mb:recording`, `wikidata`, …), without the prefix.
    pub fn keys_in<'a>(&'a self, namespace: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.keys.iter().filter_map(move |(key, _)| {
            key.strip_prefix(namespace)
                .and_then(|rest| rest.strip_prefix(':'))
        })
    }
    /// The keys in `namespace` a source may start from to derive a link or fill the card: those
    /// of [`keys_in`](Self::keys_in) not found by a [`JOIN_ONLY`] source.
    pub fn start_keys_in<'a>(&'a self, namespace: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.keys.iter().filter_map(move |(key, source)| {
            if JOIN_ONLY.contains(&source.as_str()) {
                return None;
            }
            key.strip_prefix(namespace)
                .and_then(|rest| rest.strip_prefix(':'))
        })
    }
}
/// Sources whose keys only join a link's group: no source derives a link or fills a card from
/// them ([`Subject::start_keys_in`]), so the link gains no row from an identifier nobody shared.
pub const JOIN_ONLY: &[&str] = &["wikidata_ids"];

/// What a source found for one resource. Empty means the service has nothing for it; an error
/// from [`Source::lookup`] means "retry later" and keeps the previous rows until they expire.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    pub keys: Vec<Key>,
    pub links: Vec<Link>,
    /// Facts about the object (`isrc`, `upc`, `artist`, …): shown and searchable, never joined.
    pub facts: Vec<Fact>,
    /// What was found changes the card itself (a media page's title): the resource is read again
    /// now, and its finished card takes it.
    pub reread: bool,
    /// A secondary service the source asks failed, so its part is missing from this run: what
    /// the run found stands, and the worker brings the run back after its backoff, as for a
    /// failed run (five minutes, doubling to an hour), or after this wait (the one the service
    /// named) when longer; after [`PARTIAL_RETRIES`] such runs in a row, after [`CAPPED_RETRY`].
    /// The source keeps what its missing part gave before meanwhile: everything (`keep_stored`,
    /// [`Keep::All`]), or, when that part gives facts alone, those facts by name
    /// ([`Self::keep_facts`]), while the rest of the answer replaces the rest.
    pub retry_after: Option<Duration>,
    /// Where links of the resource's group sit among its releases (`link_release`).
    pub editions: Vec<Edition>,
    /// Links whose place this run could not tell (a lookup failed, credentials were refused, a
    /// list was cut short, a cap was reached): their earlier places stay as recorded.
    pub keep: Vec<String>,
    /// Whether the rows the source recorded before and did not find again are deleted
    /// ([`Keep`]): only when every service the source asked answered.
    pub keep_stored: Keep,
    /// Facts, by name, whose rows the source recorded before stay when this run does not give
    /// them (a part of the answer that went unread; [`Self::retry_after`]), with their own expiry.
    pub keep_facts: Vec<String>,
}
/// What a run does with the rows its source recorded before and did not find again. A row that
/// stays keeps its own expiry, so one that no service gives any more leaves when it expires (at
/// most twice the source's lifetime after it was last found). Places among releases
/// (`link_release`) follow `Found::keep` whatever this says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Keep {
    /// They are deleted: every service the source asked answered, and the run's answer is whole.
    #[default]
    Nothing,
    /// A service the source asks failed or refused the operator's credentials, so part of the
    /// answer is missing, and so may be what other services are asked with: none is deleted,
    /// and what the run found is added.
    All,
}
/// A link placed for one card: on a MusicBrainz release, `rank` 0 when it is the card's own, then
/// 1, 2, … for the original edition's releases by date; or (rank 1000, no `release`) on another
/// release, as its service says. The lowest rank of a service shows (`also_on()`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edition {
    pub uri: String,
    pub release: Option<String>,
    pub rank: i16,
}
/// What a run placed, as stored: each placed link's ID and place, and the IDs of the links whose
/// places stay.
#[derive(Default)]
struct Placed {
    editions: Vec<(String, Edition)>,
    keep: Vec<String>,
}
/// A fact a source reads for a resource: a lower-case `name` (`[a-z][a-z0-9_]`, at most 32
/// bytes) and a printable `value` (at most 512 bytes). Several values of one name are kept.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fact {
    pub name: String,
    pub value: String,
}
impl Fact {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}
/// An exact join key, `{namespace}:{value}` (`mb:recording:{mbid}`, `wikidata:Q42`, `isrc:…`,
/// `upc:…`). An ISRC or a barcode is a key only where a source vouches for it: a service's own
/// record of its track or album (TIDAL, Deezer), or a MusicBrainz match that names one recording
/// (`music_sources::isrc_key`; a shared ISRC stays a fact). `via` names the hub it came through.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    pub key: String,
    pub via: String,
}
/// A derived link: `site` is the service's name as a card shows it ("Apple Music"), `via` the
/// hub or service it came through (`musicbrainz`, `wikidata`, `itunes`), `kind` a qualifier
/// such as `archived`, `at` a time that belongs to the link (an archived copy's capture).
/// `key` is the exact key that named it: the hub entity or item it is a relation or claim of
/// (`mb:recording:…`, `wikidata:Q…`), or the barcode or ISRC a service's lookup answered with
/// exactly this link. A tagged resource that is this link takes the key and joins the group;
/// one that two entities of one single-object namespace name carries both and joins no group
/// (`groups::single_object`). Set it only for
/// an exact derivation, never for a search or a name match.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub uri: String,
    pub site: String,
    pub via: String,
    pub kind: Option<String>,
    pub at: Option<DateTime<Utc>>,
    pub key: Option<String>,
}
impl Link {
    pub fn new(uri: impl Into<String>, site: impl Into<String>, via: impl Into<String>) -> Self {
        Self {
            uri: uri.into(),
            site: site.into(),
            via: via.into(),
            kind: None,
            at: None,
            key: None,
        }
    }
    /// This link, named by an exact lookup of `key`.
    pub fn keyed(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }
    /// This link as a match by metadata (an artist, a title, a length), not an exact ID: possibly
    /// the same thing. Its `kind` is [`MAYBE`]; it never carries a key, so it never joins a
    /// group, and a card shows it marked so.
    pub fn maybe(mut self) -> Self {
        self.kind = Some(MAYBE.into());
        self.key = None;
        self
    }
}
/// The `kind` of a derived link that is a match by metadata, possibly the same thing
/// ([`Link::maybe`]).
pub const MAYBE: &str = "maybe";

/// What a source's lookup may use.
#[derive(Clone)]
pub struct Context {
    pub egress: Egress,
    pub config: Arc<Config>,
}

/// One source of keys and derived links. `id` is its config name (`[also_on.sources.<id>]`)
/// and the `source` of its rows: lower-case letters, digits and `_`, at most 32 bytes.
#[async_trait]
pub trait Source: Send + Sync {
    fn id(&self) -> &'static str;
    /// Whether this source reads `subject` (by its URI's service, type or keys). No I/O.
    fn applies(&self, subject: &Subject) -> bool;
    /// How long its rows live before it runs again (they expire after twice that, so one
    /// failed refresh keeps them).
    fn ttl(&self) -> Duration {
        Duration::from_secs(30 * 86_400)
    }
    /// Before a batch of resources (their URIs): ask the service, in as few requests as it
    /// allows, what this source will ask for each, so their lookups find it cached. Best effort.
    async fn prefetch(&self, _cx: &Context, _uris: &[String]) {}
    /// Whether the configuration lets it run (a service that needs the operator's credentials
    /// is off without them).
    fn ready(&self, _config: &Config) -> bool {
        true
    }
    /// The facts of its own that a resolved card takes into its fields when it is typed
    /// ([`fill_card`](Source::fill_card)): loaded with the card's type hints
    /// (`media::TypeHints::filled`) and fingerprinted in `ResourceMeta::hinted_by`.
    fn fills(&self) -> &'static [&'static str] {
        &[]
    }
    /// Write into a resolved, typed card what its facts of [`fills`](Source::fills) give
    /// (`facts`: the live ones, none when it is off), first taking out the values it wrote before
    /// (those credited to it). Whether it wrote anything. No I/O.
    fn fill_card(&self, _facts: &[Fact], _doc: &mut ResourceMeta) -> bool {
        false
    }
    /// What its service's terms ask of a source that shows its data ([`Terms`]); `None` for none.
    fn terms(&self) -> Option<Terms> {
        None
    }
    async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<Found>;
    /// The key namespaces it records that name one object each: a group holds at most one value
    /// of each (`groups::single_object`).
    fn single_namespaces(&self) -> &'static [&'static str] {
        &[]
    }
    /// The join key a search names in one of its namespaces (`key={namespace}:{value}`),
    /// normalized as it records it; `None` for another namespace or a value that is no key.
    fn search_key(&self, _namespace: &str, _value: &str) -> Option<String> {
        None
    }
    /// Every form of key it records, on its resource or on a derived link: the namespace (the key
    /// up to its value, `openlibrary:work`) and an example value. A source that records keys
    /// lists them: each searches back as recorded (`key=`, tested by `api`'s
    /// `every_key_form_searches_back`), and in a debug build it may record no other form.
    fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }
    /// The plain name of a service it reads or links to, by a link's host (lower case, without
    /// `www.`) and URL: the name its derived links carry (`lookups::service_name`). Only for an
    /// object's own page in a form it recognizes; any other page on that host is on no service.
    fn service_name(&self, _host: &str, _url: &url::Url) -> Option<&'static str> {
        None
    }
    /// The name its derived links give the service of `uri`, a link it reads (`Netflix`): what a
    /// card of that link shows in `site` when its read named no site (`lookups::link_site`).
    /// Unlike [`service_name`](Source::service_name), it gives the link no service's place.
    fn link_site(&self, _uri: &str) -> Option<&'static str> {
        None
    }
    /// Its page in docs/sources: its own (`<id>.md`), unless it is the also-on half of an official
    /// source of another name. A lookup family's sources share their family's page.
    fn page(&self) -> &'static str {
        self.id()
    }
    /// The published limits of the services only it reads, as `(host, requests_per_second)`:
    /// each lowers its host's default pace (`limits.host_rates` overrides it), as an official
    /// source's budgets do. Services several sources or the resolver read keep theirs in
    /// `resolver::egress::PUBLISHED_RATES`.
    fn budgets(&self) -> &'static [(&'static str, f64)] {
        &[]
    }
    /// The hosts that serve its API and nothing else (no page anyone links to): while it is
    /// switched off the egress refuses them ([`off_hosts`]), so no path calls its API. Its site's
    /// own pages stay readable, and links to them from other sources stay.
    fn api_hosts(&self) -> &'static [&'static str] {
        &[]
    }
    /// The type a media link it reads names, whatever its page calls itself
    /// (`media::link_type`): `Some(None)` for a link it reads that names no one type.
    fn link_type(&self, _uri: &str) -> Option<Option<&'static str>> {
        None
    }
    /// Whether it reads [`Subject::candidates`], which are loaded for it alone.
    fn reads_candidates(&self) -> bool {
        false
    }
    /// The top-level section of the config file it owns ([`OwnSection`]), if any.
    fn section(&self) -> Option<Section> {
        None
    }
    /// The credentials `[also_on.sources.<id>]` takes for it ([`Credentials`]); `None` for none.
    fn credentials(&self) -> Option<Credentials> {
        None
    }
}

/// What a service's terms ask of a source that shows its data ([`Source::terms`]). Each field's
/// default is none.
#[derive(Clone, Copy, Debug, Default)]
pub struct Terms {
    /// It counts as switched off while it is not [`ready`](Source::ready): its stored rows are
    /// hidden at once (`also_on_source_off`) and its API hosts refused, as with `enabled =
    /// false`, instead of being read until they expire. For a service whose data may be shown
    /// only while the operator uses its API.
    pub off_until_ready: bool,
    /// The longest `limits.change_retention_days` its values may be kept in change lines while
    /// it is ready (`Config::validate` refuses more): for a service that limits how long its data
    /// is cached.
    pub retention_days_cap: Option<u32>,
    /// The credit provider of the values it writes ([`fill_card`](Source::fill_card)): one of
    /// `CreditProvider::FROM_FACTS`. A card holding such a value whose source this build lacks
    /// loses it (`media::fill`, [`refill`]).
    pub fills_as: Option<crate::model::CreditProvider>,
}
/// The credentials `[also_on.sources.<id>]` takes for a source ([`Source::credentials`]): their
/// values are never shown or logged. Each field's default is none.
#[derive(Clone, Copy, Debug, Default)]
pub struct Credentials {
    /// It takes a `token`.
    pub token: bool,
    /// The variables of its own (`PINAKES_NAME`) that fill `key` and `secret`, an app's consumer
    /// pair, when the file leaves them unset; `None` for a source that takes no such pair.
    pub app_key_variables: Option<(&'static str, &'static str)>,
}

/// Whether `source` runs under `config`: the worker and the source on, and the configuration
/// lets it ([`Source::ready`]).
pub fn runs(config: &Config, source: &dyn Source) -> bool {
    config.also_on.source_enabled(source) && source.ready(config)
}
/// Whether the source with this ID runs under `config` ([`runs`]): never in a build without it.
/// How one source asks about another, so each goes without the other's module.
pub fn runs_by_id(config: &Config, id: &str) -> bool {
    registered()
        .iter()
        .any(|s| s.id() == id && runs(config, s.as_ref()))
}
/// Whether the source with this ID is on under `config` and the worker runs
/// ([`AlsoOnConfig::source_enabled`]): never in a build without it.
pub fn enabled_by_id(config: &Config, id: &str) -> bool {
    registered()
        .iter()
        .any(|s| s.id() == id && config.also_on.source_enabled(s.as_ref()))
}
/// Whether `source` counts as switched off under `config`: by the operator, or for want of what
/// it needs to run when that switches it off ([`Terms::off_until_ready`]). A source that is not
/// switched off shows its stored rows, and what cards took from them, whether or not the worker
/// runs.
pub fn switched_off(config: &Config, source: &dyn Source) -> bool {
    !config.also_on.source_on(source)
        || (source.terms().is_some_and(|t| t.off_until_ready) && !source.ready(config))
}

/// A top-level section of the config file that one source owns and alone reads (`[tidal]`):
/// its name, the variables of its own (`PINAKES_NAME`) that set one of its keys, replacing the
/// file's value, and its checks. Its secrets are `SecretKey`s, so it shows them redacted.
pub trait OwnSection: Default + Serialize + serde::de::DeserializeOwned {
    const NAME: &'static str;
    const VARIABLES: &'static [(&'static str, &'static str)] = &[];
    fn check(&self) -> Result<()> {
        Ok(())
    }
}
/// What the configuration needs of an [`OwnSection`], whatever its type.
#[derive(Clone, Copy)]
pub struct Section {
    pub name: &'static str,
    pub variables: &'static [(&'static str, &'static str)],
    /// The section with its defaults, in its file form.
    pub default: fn() -> Value,
    /// The section as written, checked, in the form it may be shown (secrets redacted).
    pub shown: fn(&Value) -> Result<Value>,
}
impl Section {
    pub fn of<T: OwnSection>() -> Self {
        fn default<T: OwnSection>() -> Value {
            serde_json::to_value(T::default()).expect("a config section serializes")
        }
        fn shown<T: OwnSection>(value: &Value) -> Result<Value> {
            let section: T = serde_json::from_value(value.clone())?;
            section.check()?;
            Ok(serde_json::to_value(section)?)
        }
        Self {
            name: T::NAME,
            variables: T::VARIABLES,
            default: default::<T>,
            shown: shown::<T>,
        }
    }
}
/// The config sections the sources own ([`Source::section`]).
pub fn sections() -> impl Iterator<Item = Section> {
    registered().iter().filter_map(|s| s.section())
}

/// A hub's answer over its read's cap is no answer: asking again would read the same megabytes.
/// The run records `fallback` (what the link's URL alone proves, if anything) instead of failing.
pub fn unless_over_cap(found: Result<Found>, fallback: impl FnOnce() -> Found) -> Result<Found> {
    match found {
        Err(e) if crate::resolver::egress::over_cap(&e) => Ok(fallback()),
        found => found,
    }
}
/// What a Wikidata item's Q-id alone proves: the item's key. The fallback of a read of the item
/// that is over its cap ([`unless_over_cap`]).
pub fn wikidata_key(qid: &str) -> Found {
    Found {
        keys: crate::hubs::key::wikidata(qid)
            .map(|key| Key {
                key,
                via: "wikidata".into(),
            })
            .into_iter()
            .collect(),
        ..Default::default()
    }
}
/// Every source this build has: these, then each lookup family's ([`crate::lookups::FAMILIES`]).
pub fn registry() -> Vec<Arc<dyn Source>> {
    // In this order: each source sees the keys the ones before it found.
    let own: Vec<Arc<dyn Source>> = vec![
        Arc::new(service::ServiceSource),
        Arc::new(tidal::Tidal),
        Arc::new(spotify::Spotify),
        Arc::new(musicbrainz::MusicBrainzSource),
        Arc::new(musicbrainz_entity::MusicBrainzEntitySource),
        Arc::new(musicbrainz_containment::MusicBrainzContainment),
        Arc::new(performers::PerformersSource),
        Arc::new(wikidata::WikidataSource),
        // Before the barcode lookups: a Discogs release's barcodes are keys.
        Arc::new(crate::sources::discogs::also_on::Discogs),
        Arc::new(deezer::DeezerSource),
        // After every source that keys a track's ISRC or an album's barcode (a service's own
        // record, Deezer's, the hubs'), before `editions` places its links.
        Arc::new(spotify_isrc::SpotifyIsrc),
        Arc::new(tidal_isrc::TidalIsrc),
        Arc::new(itunes::ItunesSource),
        Arc::new(itunes_song::ItunesSong),
        Arc::new(youtube_match::YoutubeMatch),
        Arc::new(wikipedia::WikipediaSource),
        Arc::new(wikidata_item::WikidataItemSource),
        Arc::new(books::Books),
        Arc::new(films::Films),
        // After `films`: it starts from the IMDb ID `films` keys.
        Arc::new(tmdb::Tmdb),
        Arc::new(podcasts::Podcasts),
        Arc::new(product_keys::ProductKeys),
        Arc::new(own_ids::OwnIds),
        // After `own_ids`: a link its own service's record keys to an item is left to it.
        Arc::new(wikidata_ids::WikidataIds),
        Arc::new(crate::sources::open_food_facts::also_on::OpenFoodFacts),
        Arc::new(crate::sources::stack_exchange::also_on::StackExchange),
        Arc::new(crate::sources::media_records::titles::Titles),
        Arc::new(crate::sources::federal_register::also_on::FederalRegister),
        Arc::new(crate::sources::mempool::also_on::Explorers),
    ];
    own.into_iter()
        .chain(crate::lookups::FAMILIES.iter().flat_map(|f| f.sources()))
        // Last: it places the links every source before it found.
        .chain(std::iter::once(
            Arc::new(editions::Editions) as Arc<dyn Source>
        ))
        .collect()
}
/// Every source this build has, built once: for the questions a source answers from a link alone
/// (its key namespaces, service names, media types).
pub fn registered() -> &'static [Arc<dyn Source>] {
    static ALL: std::sync::OnceLock<Vec<Arc<dyn Source>>> = std::sync::OnceLock::new();
    ALL.get_or_init(registry)
}
/// Write the sources this build has that are switched off (by the operator, or a source
/// [`Terms::off_until_ready`] that is not ready) to `also_on_source_off`,
/// which every read of keys, facts and derived links leaves out (cards, `also_on`, search,
/// grouping): a source switched off stops showing at once, its rows kept until they expire, and
/// shows again when switched on. A change regroups what its rows name (the table's trigger), and
/// the cards holding its keys or facts are due at once: what it gave a card itself (a title's
/// name, a type) leaves, or comes back, at that read (`media::outdated` keeps a 304 from holding
/// it). A final card is read once too, unless it is too complex to parse (`too_complex`, which only
/// a re-extraction revives). The cards no refresh reads are seen to by [`unhint`] (after
/// the start, [`unhint_after_start`], and in every maintenance pass), which a change here makes run
/// (`also_on_unhint_due`). The rows of a source this build no longer has are read as before. Run at
/// startup, before the workers.
pub async fn configure(pool: &PgPool, config: &Config) -> Result<()> {
    let off: Vec<&str> = registered()
        .iter()
        .filter(|s| switched_off(config, s.as_ref()))
        .map(|s| s.id())
        .collect();
    let mut tx = pool.begin().await?;
    let mut changed: Vec<String> = sqlx::query_scalar(
        "DELETE FROM also_on_source_off WHERE NOT source=ANY($1) RETURNING source",
    )
    .bind(&off)
    .fetch_all(&mut *tx)
    .await?;
    changed.extend(
        sqlx::query_scalar::<_, String>(
            "INSERT INTO also_on_source_off(source) SELECT unnest($1::text[]) ON CONFLICT DO NOTHING RETURNING source",
        )
        .bind(&off)
        .fetch_all(&mut *tx)
        .await?,
    );
    if !changed.is_empty() {
        // Many resources' rows, in no particular order.
        crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Exclusive).await?;
        // What the table's trigger does for a source's own keys, for the catalogue's recordings a
        // switched source confirms (`via`, `record`).
        sqlx::query("WITH bumped AS (UPDATE resource r SET group_revision=r.group_revision+1 WHERE r.id IN (SELECT resource_id FROM resource_key WHERE source='catalogue' AND via=ANY($1) AND key COLLATE \"C\">='mb:recording:' AND key COLLATE \"C\"<'mb:recording;') RETURNING r.id) INSERT INTO group_dirty(resource_id) SELECT id FROM bumped ON CONFLICT DO NOTHING")
            .bind(&changed)
            .execute(&mut *tx)
            .await?;
        // A final card is read once too (its next save makes it final again): a switch is rare.
        // Not one too complex to parse: it has no card, and only a re-extraction revives it.
        let due = sqlx::query("UPDATE resource SET final=false,next_attempt_at=now(),refresh_at=now(),priority_at=coalesce(priority_at,now()) WHERE id IN (SELECT resource_id FROM resource_key WHERE source=ANY($1) UNION SELECT resource_id FROM resource_fact WHERE source=ANY($1)) AND NOT dead_letter AND last_error IS DISTINCT FROM 'too_complex'")
            .bind(&changed)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tracing::info!(sources = ?changed, due, "also-on sources switched: the cards holding their rows are read again");
        // The cards no refresh reads are looked at again (`unhint`).
        sqlx::query("SELECT nextval('also_on_unhint_due')")
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if !off.is_empty() {
        tracing::info!(sources = ?off, "also-on sources switched off: their stored rows are not read");
    }
    Ok(())
}
/// [`unhint`] once, after the daemon has started (its listener open), as a step that never stops
/// it: a failure is logged, and the next start tries again.
pub async fn unhint_after_start(pool: PgPool) {
    match unhint(&pool).await {
        Ok((reread, cards)) if reread + cards > 0 => tracing::info!(
            reread,
            cards,
            "cards that hold what switched-off also-on sources wrote: final ones read again, dead-lettered ones without it"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(
            kind = crate::resolver::error_class(&error),
            "the cards that hold what switched-off also-on sources wrote were not all read; the next start tries again"
        ),
    }
}
/// The cards that hold what the sources `off` wrote (`hinted_by`) and that no read brings back
/// otherwise: a final one is due once (its read takes what the sources on give, and nothing of
/// those off); a dead-lettered one, which no read reaches until a new reference, loses it from
/// its stored card (`media::unhint`), each under its row lock with its change line
/// (`changes::rewrite`), in batches of [`REFILL_BATCH`]. The sources are those switched off
/// (`also_on_source_off`). Its scans run only when such cards may have changed since its last
/// completed run (`also_on_unhint_due` moved: a switch, or such a card became final or
/// dead-lettered); then that run is recorded (`also_on_unhint_done`). The marker moves before
/// the card's transaction commits, so a run that read it may scan before the card is seen: a
/// marker is recorded once after one run (`is_called` false) and settled by the next
/// (`is_called` true), which scans again and finds such a card. The cards made due and
/// rewritten.
pub async fn unhint(pool: &PgPool) -> Result<(u64, u64)> {
    const FINAL: &str = "final AND NOT dead_letter AND osm_id IS NULL AND doc->'hinted_by' ?| $1";
    let (due, done, settled): (i64, i64, bool) = sqlx::query_as("SELECT (SELECT last_value+is_called::int FROM also_on_unhint_due),last_value,is_called FROM also_on_unhint_done")
        .fetch_one(pool)
        .await?;
    if due == done && settled {
        return Ok((0, 0));
    }
    // The second run for one marker settles it; a marker that moved is recorded once more.
    let settles = due == done;
    let off: Vec<String> = sqlx::query_scalar("SELECT source FROM also_on_source_off")
        .fetch_all(pool)
        .await?;
    let off: Vec<&str> = off.iter().map(String::as_str).collect();
    let off = off.as_slice();
    let record = || async {
        // What moved meanwhile is read at the next start.
        sqlx::query("SELECT setval('also_on_unhint_done',$1,$2)")
            .bind(due)
            .bind(settles)
            .execute(pool)
            .await
    };
    if off.is_empty() {
        record().await?;
        return Ok((0, 0));
    }
    // Looked for first without a lock: the write order is taken only when there is one.
    let any: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM resource WHERE {FINAL})"
    ))
    .bind(off)
    .fetch_one(pool)
    .await?;
    let mut reread = 0;
    if any {
        let mut tx = pool.begin().await?;
        // Many resources' rows, in no particular order.
        crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Exclusive).await?;
        reread = sqlx::query(&format!("UPDATE resource SET final=false,next_attempt_at=now(),refresh_at=now(),priority_at=coalesce(priority_at,now()) WHERE {FINAL}"))
            .bind(off)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
    }
    let mut rewritten_cards = 0;
    let mut after = String::new();
    loop {
        let rows: Vec<(String, Value)> = sqlx::query_as("SELECT id,doc FROM resource WHERE dead_letter AND id>$1 AND osm_id IS NULL AND doc->'hinted_by' ?| $2 ORDER BY id LIMIT $3")
            .bind(&after)
            .bind(off)
            .bind(REFILL_BATCH)
            .fetch_all(pool)
            .await?;
        let Some((last, _)) = rows.last() else { break };
        after = last.clone();
        for (id, doc) in rows {
            let Ok(mut doc) = serde_json::from_value::<ResourceMeta>(doc) else {
                continue;
            };
            if !media::unhint(off, &mut doc) {
                continue;
            }
            // Under the row lock, against the card as it is then (a read may have replaced it).
            let rewritten = crate::changes::rewrite(
                pool,
                &id,
                || async { Ok(()) },
                |doc, ()| media::unhint(off, doc),
            )
            .await?;
            rewritten_cards += u64::from(rewritten);
        }
    }
    record().await?;
    Ok((reread, rewritten_cards))
}
/// The API hosts ([`Source::api_hosts`]) of the sources that do not run under `config`: switched
/// off (or not ready, for a source [`Terms::off_until_ready`]), or the worker off. The egress
/// refuses them (`EgressConfig::off_hosts`).
pub fn off_hosts(config: &Config) -> Vec<String> {
    registered()
        .iter()
        .filter(|s| !config.also_on.enabled || switched_off(config, s.as_ref()))
        .flat_map(|s| s.api_hosts().iter().map(|h| (*h).to_owned()))
        .collect()
}
/// Every also-on source's published host limits ([`Source::budgets`]).
pub fn budgets() -> impl Iterator<Item = (&'static str, f64)> {
    registered()
        .iter()
        .flat_map(|s| s.budgets().iter().copied())
}
/// The source IDs `[also_on.sources]` may name.
pub fn source_ids() -> Vec<&'static str> {
    registry().iter().map(|s| s.id()).collect()
}

/// Whether a key is of one of `forms` (`Source::key_forms`): its namespace, then `:` and a value.
pub fn of_form(forms: &[(&str, &str)], key: &str) -> bool {
    forms.iter().any(|(namespace, _)| {
        key.strip_prefix(namespace)
            .and_then(|rest| rest.strip_prefix(':'))
            .is_some_and(|value| !value.is_empty())
    })
}
/// In a debug build, every key a source that lists its forms (`Source::key_forms`) records, on
/// its resource or on a derived link, is of one of them: a form it does not list might not
/// search back.
fn check_key_forms(source: &dyn Source, found: &Found) {
    let forms = source.key_forms();
    if !cfg!(debug_assertions) || forms.is_empty() {
        return;
    }
    let links = found.links.iter().filter_map(|l| l.key.as_deref());
    for key in found.keys.iter().map(|k| k.key.as_str()).chain(links) {
        if let Some(key) = normal_key(key).filter(|k| valid_key(k)) {
            assert!(
                of_form(forms, &key),
                "{} records {key}, a form its key_forms does not list",
                source.id()
            );
        }
    }
}

fn token(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
/// A key as stored: a lower-case namespace (letters, digits, `-`, `_`, and `:` between its
/// parts, e.g. `mb:recording`), then `:` and a value of printable characters without spaces;
/// 3–512 bytes. A DOI's value may hold `:` itself (`doi:10.46298/lmcs-20(1:8)2024`).
pub fn valid_key(key: &str) -> bool {
    let split = match key.split_once(':') {
        Some(("doi", value)) => Some(("doi", value)),
        _ => key.rsplit_once(':'),
    };
    let Some((namespace, value)) = split else {
        return false;
    };
    (3..=512).contains(&key.len())
        && !namespace.is_empty()
        && namespace.split(':').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        })
        && !value.is_empty()
        && value.chars().all(|c| !c.is_control() && !c.is_whitespace())
}

/// A derived link as stored: its resource ID, its normalised URI and the link.
type CheckedLink = (String, String, Link);
/// A fact's name and value as stored.
pub(crate) fn valid_fact(f: &Fact) -> bool {
    let name = f.name.as_bytes();
    (1..=32).contains(&name.len())
        && name[0].is_ascii_lowercase()
        && name
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
        && (1..=512).contains(&f.value.len())
        && f.value.trim() == f.value
        && !f.value.chars().any(char::is_control)
}
/// A source's result, checked and bounded: keys valid, links HTTP(S) URLs that are not the
/// resource itself (normalised, deduplicated by their resource ID), sites and vias well formed,
/// facts well formed and each once.
fn checked(
    resource_id: &str,
    found: Found,
    cfg: &AlsoOnConfig,
) -> (Vec<Key>, Vec<CheckedLink>, Vec<Fact>, Placed) {
    let mut facts: Vec<Fact> = found
        .facts
        .into_iter()
        .filter_map(|mut f| {
            if let Some(normal) = identifier(&f.name) {
                f.value = normal(&f.value)?;
            }
            Some(f)
        })
        .filter(valid_fact)
        .collect();
    facts.sort();
    facts.dedup();
    // The cap cuts the many values of one name (a recording's ISRCs) before a name's one value
    // (its MBID, the MBID it was merged from, its artist), so those always fit.
    let mut per_name: std::collections::HashMap<String, usize> = Default::default();
    for f in &facts {
        *per_name.entry(f.name.clone()).or_default() += 1;
    }
    facts.sort_by_key(|f| per_name[&f.name] > 1);
    facts.truncate(cfg.facts_per_source);
    facts.sort();
    let mut keys: Vec<Key> = found
        .keys
        .into_iter()
        .filter_map(|mut k| {
            k.key = normal_key(&k.key)?;
            Some(k)
        })
        .filter(|k| valid_key(&k.key) && token(&k.via))
        .collect();
    keys.sort();
    keys.dedup_by(|a, b| a.key == b.key);
    // As for facts: the cap cuts the many keys of one namespace (a recording's ISRCs) before a
    // namespace's one key (its MBID, its Q-id), so those always fit.
    let namespace = |key: &str| key.rsplit_once(':').map_or(key, |(n, _)| n).to_owned();
    let mut per_namespace: std::collections::HashMap<String, usize> = Default::default();
    for k in &keys {
        *per_namespace.entry(namespace(&k.key)).or_default() += 1;
    }
    keys.sort_by_key(|k| per_namespace[&namespace(&k.key)] > 1);
    keys.truncate(cfg.keys_per_source);
    keys.sort();
    // In the source's order (its best first), each link once.
    let mut links = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if cfg.derive_links {
        for mut link in found.links {
            if links.len() == cfg.links_per_source {
                break;
            }
            let site = link.site.trim().to_owned();
            if site.is_empty()
                || site.len() > 128
                || site.chars().any(char::is_control)
                || !token(&link.via)
                || link.kind.as_deref().is_some_and(|k| {
                    !(1..=32).contains(&k.len())
                        || !k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                })
                || refused_link(&link.uri)
            {
                continue;
            }
            // A match is never a key.
            if link.kind.as_deref() == Some(MAYBE) {
                link.key = None;
            }
            // A link is stored under its root spelling (`alias::root`, when that is a URL): a
            // tagged resource that is the same object under another spelling is its root, and
            // the link names that root.
            let root = link_root(&link.uri);
            let Ok((id, uri, scheme)) = crate::model::identity(&root) else {
                continue;
            };
            if !matches!(scheme.as_str(), "http" | "https") || id == resource_id || uri.len() > 2048
            {
                continue;
            }
            // A key that is not a valid key is dropped; the link stays.
            link.key = link
                .key
                .as_deref()
                .and_then(normal_key)
                .filter(|k| valid_key(k));
            if seen.insert(id.clone()) {
                link.site = site;
                links.push((id, uri, link));
            }
        }
    }
    // Each placed link once, at its best rank, under the ID its link or member card has.
    let stored = |uri: &str| {
        crate::model::identity(&link_root(uri))
            .ok()
            .map(|(id, ..)| id)
            .filter(|id| id != resource_id)
    };
    let mut editions: Vec<(String, Edition)> = found
        .editions
        .into_iter()
        .filter_map(|mut e| {
            e.release = match e.release {
                Some(release) => Some(crate::hubs::mbid(&release)?),
                None => None,
            };
            let id = stored(&e.uri)?;
            (0..=1000).contains(&e.rank).then_some((id, e))
        })
        .collect();
    editions.sort_by(|a, b| (&a.0, a.1.rank, &a.1.release).cmp(&(&b.0, b.1.rank, &b.1.release)));
    editions.dedup_by(|a, b| a.0 == b.0);
    editions.truncate(CANDIDATES as usize);
    let mut keep: Vec<String> = found.keep.iter().filter_map(|uri| stored(uri)).collect();
    keep.sort();
    keep.dedup();
    keep.truncate(CANDIDATES as usize);
    (keys, links, facts, Placed { editions, keep })
}
/// Whether a source's link is refused for a credential: one that does not parse or has user
/// info, or that carries a credential as written or under its root spelling (the rule documents
/// follow, `capability::names_credential`). Refused, never stripped.
pub fn refused_link(uri: &str) -> bool {
    url::Url::parse(uri).map_or(true, |u| !u.username().is_empty() || u.password().is_some())
        || crate::capability::names_credential(uri)
        || crate::capability::names_credential(&link_root(uri))
}
/// The spelling a link is stored under: its root (`alias::root`) when that is a URL.
pub(crate) fn link_root(uri: &str) -> String {
    crate::alias::root(uri)
        .map(|a| a.root)
        .filter(|r| r.starts_with("http"))
        .unwrap_or_else(|| uri.to_owned())
}

/// ISRCs and barcodes have one stored form (`music::isrc`, `barcode::gtin13`), as keys and facts.
fn identifier(namespace: &str) -> Option<fn(&str) -> Option<String>> {
    match namespace {
        "isrc" => Some(crate::music::isrc),
        "upc" => Some(crate::barcode::gtin13),
        _ => None,
    }
}
/// A key in its stored form; a malformed ISRC or barcode is no key.
fn normal_key(key: &str) -> Option<String> {
    match key.split_once(':') {
        Some((namespace, value)) => match identifier(namespace) {
            Some(normal) => Some(format!("{namespace}:{}", normal(value)?)),
            None => Some(key.to_owned()),
        },
        None => Some(key.to_owned()),
    }
}
/// Replace `source`'s keys and links for `resource_id` with `found` (checked and bounded); they
/// live for twice `ttl`. A run with part of its answer missing deletes none of the source's rows
/// (`Found::keep_stored`, [`Keep`]).
pub async fn record(
    pool: &PgPool,
    resource_id: &str,
    source: &str,
    found: Found,
    ttl: Duration,
    cfg: &AlsoOnConfig,
) -> Result<()> {
    anyhow::ensure!(token(source), "invalid source id {source}");
    let mut keep_stored = found.keep_stored;
    let mut keep_facts = found.keep_facts.clone();
    let (mut keys, mut links, mut facts, mut placed) = checked(resource_id, found, cfg);
    let expires = Utc::now()
        + chrono::Duration::from_std(ttl.saturating_mul(2)).unwrap_or(chrono::Duration::days(60));
    let mut tx = pool.begin().await?;
    // The write order first, then the resource rows this run's triggers update (its own, and
    // those its keyed links name, now and before, a link taken over from another source
    // included) in ID order, so neither a save nor two runs naming each other deadlock.
    lock_writers(&mut tx).await?;
    let named: Vec<&str> = std::iter::once(resource_id)
        .chain(
            links
                .iter()
                .filter(|(_, _, l)| l.key.is_some())
                .map(|(id, ..)| id.as_str()),
        )
        .collect();
    let link_ids: Vec<&str> = links.iter().map(|(id, ..)| id.as_str()).collect();
    sqlx::query("SELECT 1 FROM resource WHERE id=ANY($1::text[] || ARRAY(SELECT link_id FROM derived_link WHERE resource_id=$2 AND (source=$3 OR link_id=ANY($4)) AND key IS NOT NULL)) ORDER BY id FOR NO KEY UPDATE")
        .bind(&named)
        .bind(resource_id)
        .bind(source)
        .bind(&link_ids)
        .execute(&mut *tx)
        .await?;
    // Read again under the locks, for a lookup that ran while its resource changed. One that
    // became an alias meanwhile gets nothing: an alias is read as its root and runs no lookups
    // (`subject`). A social post found gone meanwhile writes nothing, and its rows go.
    let now: Option<(Value, bool)> = sqlx::query_as("SELECT doc,EXISTS(SELECT 1 FROM resource_alias WHERE alias_id=$1) FROM resource WHERE id=$1")
        .bind(resource_id)
        .fetch_optional(&mut *tx)
        .await?;
    if now.as_ref().is_some_and(|(_, alias)| *alias) {
        return Ok(());
    }
    if now
        .and_then(|(doc, _)| serde_json::from_value::<ResourceMeta>(doc).ok())
        .is_some_and(|doc| crate::changes::gone_social(&doc))
    {
        (keys, links, facts, placed) = Default::default();
        keep_stored = Keep::Nothing;
        keep_facts.clear();
    }
    // Observed, never decided: every producer keys the recording that stands for a set of
    // duplicates (`music_sources::recording_key`), so two MusicBrainz recordings on one resource
    // are sources that truly disagree. Both keys are stored and `groups::single_object` refuses
    // the join, as for any conflicting single-object key; the run only counts it.
    let mut recordings: Vec<&str> = keys
        .iter()
        .filter(|k| k.key.starts_with("mb:recording:"))
        .map(|k| k.key.as_str())
        .collect();
    recordings.sort_unstable();
    recordings.dedup();
    let disagrees = match recordings.as_slice() {
        [] => false,
        [mine] => sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM resource_key WHERE resource_id=$1 AND source<>$2 AND NOT (source='catalogue' AND (via IN ('catalogue',$2) OR via IN (SELECT source FROM also_on_source_off))) AND key LIKE 'mb:recording:%' AND key<>$3 AND expires_at>now() AND source NOT IN (SELECT source FROM also_on_source_off))")
            .bind(resource_id)
            .bind(source)
            .bind(*mine)
            .fetch_one(&mut *tx)
            .await?,
        _ => true,
    };
    if disagrees {
        crate::telemetry::also_on_recording_key_conflict(source);
        tracing::warn!(resource = %resource_id, source, "sources key different recordings; the resource joins no recording group");
    }
    let key_rows: Vec<Value> = keys
        .iter()
        .map(|k| serde_json::json!({"key": k.key, "via": k.via}))
        .collect();
    if keep_stored == Keep::Nothing {
        sqlx::query("DELETE FROM resource_key WHERE resource_id=$1 AND source=$2 AND NOT key=ANY(SELECT v->>'key' FROM jsonb_array_elements($3) v)")
            .bind(resource_id).bind(source).bind(Value::from(key_rows.clone())).execute(&mut *tx).await?;
    }
    // A key whose source is switched off, or let it expire, is this source's from now on: no
    // read shows such a row, though this source vouches for the key. `key` is set so that the
    // resource is regrouped as for a new key (the triggers on `key`).
    sqlx::query("UPDATE resource_key t SET key=t.key,source=$2,via=v->>'via',seen_at=now(),expires_at=$4 FROM jsonb_array_elements($3) v WHERE t.resource_id=$1 AND t.key=v->>'key' AND t.source<>$2 AND (t.expires_at<=now() OR t.source IN (SELECT source FROM also_on_source_off))")
        .bind(resource_id).bind(source).bind(Value::from(key_rows.clone())).bind(expires).execute(&mut *tx).await?;
    // A recording the resource's catalogue card named first is one this source vouches for too:
    // the row's `via` is this source while it does, and grouping keeps the recording beside
    // another source's (`groups::standing_recordings`).
    sqlx::query("UPDATE resource_key t SET key=t.key,via=CASE WHEN f.found THEN $2 ELSE 'catalogue' END FROM (SELECT k.key, EXISTS(SELECT 1 FROM jsonb_array_elements($3) v WHERE v->>'key'=k.key) AS found FROM resource_key k WHERE k.resource_id=$1 AND k.source='catalogue' AND k.key LIKE 'mb:recording:%') f WHERE t.resource_id=$1 AND t.key=f.key AND ((f.found AND (t.via='catalogue' OR t.via IN (SELECT source FROM also_on_source_off))) OR (NOT f.found AND $4 AND t.via=$2))")
        .bind(resource_id).bind(source).bind(Value::from(key_rows.clone())).bind(keep_stored == Keep::Nothing).execute(&mut *tx).await?;
    // A key another live source vouches for keeps that source; this one adds nothing to it.
    sqlx::query("INSERT INTO resource_key(resource_id,key,source,via,expires_at) SELECT $1,v->>'key',$2,v->>'via',$4 FROM jsonb_array_elements($3) v ON CONFLICT(resource_id,key) DO UPDATE SET seen_at=now(),expires_at=greatest(resource_key.expires_at,excluded.expires_at) WHERE resource_key.source=excluded.source")
        .bind(resource_id).bind(source).bind(Value::from(key_rows)).bind(expires).execute(&mut *tx).await?;
    let link_rows: Vec<Value> = links
        .iter()
        .map(|(id, uri, l)| serde_json::json!({"id": id, "uri": uri, "site": l.site, "via": l.via, "kind": l.kind, "at": l.at, "key": l.key}))
        .collect();
    if keep_stored == Keep::Nothing {
        sqlx::query("DELETE FROM derived_link WHERE resource_id=$1 AND source=$2 AND NOT link_id=ANY(SELECT v->>'id' FROM jsonb_array_elements($3) v)")
            .bind(resource_id).bind(source).bind(Value::from(link_rows.clone())).execute(&mut *tx).await?;
    }
    // A keyed link this run takes over from a source that is switched off or let it expire
    // (below) names its resource again with the same key: that resource is regrouped, as the
    // link's trigger does only for a key that changes.
    sqlx::query("WITH taken AS (SELECT t.link_id FROM derived_link t JOIN jsonb_array_elements($3) v ON t.link_id=v->>'id' WHERE t.resource_id=$1 AND t.source<>$2 AND (t.expires_at<=now() OR t.source IN (SELECT source FROM also_on_source_off)) AND t.key IS NOT NULL AND t.key=v->>'key' AND v->>'kind' IS DISTINCT FROM 'maybe'), bumped AS (UPDATE resource r SET group_revision=r.group_revision+1 FROM taken n WHERE r.id=n.link_id RETURNING r.id) INSERT INTO group_dirty(resource_id) SELECT id FROM bumped ON CONFLICT DO NOTHING")
        .bind(resource_id).bind(source).bind(Value::from(link_rows.clone())).execute(&mut *tx).await?;
    // A link another source derived first stays that source's, unless it is a maybe (a match by
    // metadata) and this one is not: the exact row takes it over, its source, kind and key too, so
    // the maybe source neither writes it back nor deletes it when it stops finding the link. A
    // link whose source is switched off, or let it expire, is taken over the same way.
    sqlx::query("INSERT INTO derived_link(resource_id,link_id,uri,site,source,via,kind,captured_at,key,expires_at) SELECT $1,v->>'id',v->>'uri',v->>'site',$2,v->>'via',v->>'kind',(v->>'at')::timestamptz,v->>'key',$4 FROM jsonb_array_elements($3) v ON CONFLICT(resource_id,link_id) DO UPDATE SET source=excluded.source,uri=excluded.uri,site=excluded.site,via=excluded.via,kind=excluded.kind,captured_at=excluded.captured_at,key=excluded.key,seen_at=now(),expires_at=excluded.expires_at WHERE derived_link.source=excluded.source OR (derived_link.kind='maybe' AND excluded.kind IS DISTINCT FROM 'maybe') OR derived_link.expires_at<=now() OR derived_link.source IN (SELECT source FROM also_on_source_off)")
        .bind(resource_id).bind(source).bind(Value::from(link_rows)).bind(expires).execute(&mut *tx).await?;
    let fact_rows: Vec<Value> = facts
        .iter()
        .map(|f| serde_json::json!({"name": f.name, "value": f.value}))
        .collect();
    if keep_stored == Keep::Nothing {
        sqlx::query("DELETE FROM resource_fact WHERE resource_id=$1 AND source=$2 AND NOT (name,value) IN (SELECT v->>'name',v->>'value' FROM jsonb_array_elements($3) v) AND NOT name=ANY($4)")
            .bind(resource_id).bind(source).bind(Value::from(fact_rows.clone())).bind(&keep_facts).execute(&mut *tx).await?;
    }
    // A recording's artist or length taken over from a switched-off source (below) counts for
    // the same-recording hint again: the recording is read again, as the fact's trigger marks it
    // only for a value that changes or a row that had expired.
    sqlx::query("INSERT INTO same_recording_dirty(resource_id) SELECT r.id FROM resource r WHERE r.id=$1 AND r.type_path @> ARRAY['MusicRecording'] AND EXISTS(SELECT 1 FROM resource_fact t JOIN jsonb_array_elements($3) v ON t.name=v->>'name' AND t.value=v->>'value' WHERE t.resource_id=$1 AND t.source<>$2 AND t.name IN ('artist','duration') AND t.expires_at>now() AND t.source IN (SELECT source FROM also_on_source_off)) ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=excluded.next_attempt_at WHERE same_recording_dirty.next_attempt_at>excluded.next_attempt_at")
        .bind(resource_id).bind(source).bind(Value::from(fact_rows.clone())).execute(&mut *tx).await?;
    // A fact another live source already reports keeps that source; one whose source is
    // switched off, or let it expire, is this source's from now on.
    sqlx::query("INSERT INTO resource_fact(resource_id,name,value,source,expires_at) SELECT $1,v->>'name',v->>'value',$2,$4 FROM jsonb_array_elements($3) v ON CONFLICT(resource_id,name,value) DO UPDATE SET source=excluded.source,seen_at=now(),expires_at=greatest(resource_fact.expires_at,excluded.expires_at) WHERE resource_fact.source=excluded.source OR resource_fact.expires_at<=now() OR resource_fact.source IN (SELECT source FROM also_on_source_off)")
        .bind(resource_id).bind(source).bind(Value::from(fact_rows)).bind(expires).execute(&mut *tx).await?;
    let edition_rows: Vec<Value> = placed
        .editions
        .iter()
        .map(|(id, e)| serde_json::json!({"id": id, "release": e.release, "rank": e.rank}))
        .collect();
    // A link whose place this run could not tell keeps the one recorded before.
    sqlx::query("DELETE FROM link_release WHERE resource_id=$1 AND source=$2 AND NOT link_id=ANY(SELECT v->>'id' FROM jsonb_array_elements($3) v) AND NOT link_id=ANY($4)")
        .bind(resource_id).bind(source).bind(Value::from(edition_rows.clone())).bind(&placed.keep).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO link_release(resource_id,link_id,release,rank,source,expires_at) SELECT $1,v->>'id',(v->>'release')::uuid,(v->>'rank')::smallint,$2,$4 FROM jsonb_array_elements($3) v ON CONFLICT(resource_id,link_id) DO UPDATE SET release=excluded.release,rank=excluded.rank,seen_at=now(),expires_at=excluded.expires_at WHERE link_release.source=excluded.source")
        .bind(resource_id).bind(source).bind(Value::from(edition_rows)).bind(expires).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

/// Run the sources of `ids` again in ten minutes, those `editions` reads (a MusicBrainz key): a change of
/// their groups (a member joining or leaving, a link becoming an alias) changes the links their
/// cards may show, which it places. A card due later than ten minutes from now is due then. One
/// due sooner, or due already, keeps its time, a microsecond later: were that time the worker's
/// lease on it (one that has run out while its batch still runs, too), the batch's end must not
/// find the lease unchanged (`drain_leased` writes the next run only over its own lease), so the
/// mark stands as a save's does and the card runs again when the lease has run out. A due card
/// no worker holds stays due.
pub(crate) async fn requeue_placed(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[String],
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    // In ten minutes: the changes a regrouping makes at once come to one run per card.
    sqlx::query("INSERT INTO also_on_dirty(resource_id,next_attempt_at) SELECT DISTINCT k.resource_id,now()+interval '10 minutes' FROM resource_key k WHERE k.resource_id=ANY($1) AND (k.key LIKE 'mb:recording:%' OR k.key LIKE 'mb:release:%' OR k.key LIKE 'mb:release-group:%') ORDER BY 1 ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=CASE WHEN also_on_dirty.next_attempt_at>excluded.next_attempt_at THEN excluded.next_attempt_at ELSE also_on_dirty.next_attempt_at+interval '1 microsecond' END")
        .bind(ids)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The write order (`store::lock_writers`) shared, as saves take it, and the alias lock: a run
/// locks rows of several resources in an order of its own (ID order), which a shared writer may
/// meet the other way round.
async fn lock_writers(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    crate::store::lock_writers(tx, crate::store::WriteOrder::Shared).await?;
    crate::alias::lock(tx).await
}

/// Take out of every stored card the values written from facts (`Source::fill_card`) that its
/// sources' live facts no longer give (`media::unfill`): their rows expired (a TMDB answer older
/// than its rows live), the source is switched off or gone from the build, or it answers
/// otherwise now. For cards no reading brings back (final, dead-lettered, orphaned, or not due
/// yet); a card that is read again takes what the live facts give then. It only removes: a stale
/// card is rewritten under its row lock, checked again against the facts read under it, with its
/// change line (`changes::rewrite`); nothing else of it changes, and a card that is current is
/// never locked. It reads only cards of the types such values fill
/// (`CreditProvider::filled_types`, by the `type_path` index), never every card. In batches of
/// [`REFILL_BATCH`], until none is left or `stop`; the number rewritten.
pub async fn refill(pool: &PgPool, stop: impl Fn() -> bool) -> Result<u64> {
    let fillers: Vec<&str> = registered()
        .iter()
        .filter(|s| !s.fills().is_empty())
        .map(|s| s.id())
        .collect();
    // The providers whose values are written from facts, as stored, and the only card types
    // that can hold them.
    let from_facts = crate::model::CreditProvider::FROM_FACTS;
    let providers: Vec<String> = from_facts
        .iter()
        .filter_map(|p| serde_json::to_value(p).ok()?.as_str().map(str::to_owned))
        .collect();
    let mut types: Vec<&str> = from_facts
        .iter()
        .flat_map(|p| p.filled_types())
        .copied()
        .collect();
    types.sort();
    types.dedup();
    let mut done = 0;
    let mut after = String::new();
    while !types.is_empty() && !stop() {
        // Only cards of those types (the `type_path` index), in ID order.
        let rows: Vec<(String, Value)> = sqlx::query_as("SELECT id,doc FROM resource WHERE type_path && $5::text[] AND id>$1 AND osm_id IS NULL AND (doc->'hinted_by' ?| $2 OR EXISTS(SELECT 1 FROM jsonb_array_elements(CASE jsonb_typeof(doc->'credits') WHEN 'array' THEN doc->'credits' ELSE '[]' END) c WHERE c->>'provider'=ANY($3))) ORDER BY id LIMIT $4")
            .bind(&after)
            .bind(&fillers)
            .bind(&providers)
            .bind(REFILL_BATCH)
            .bind(&types)
            .fetch_all(pool)
            .await?;
        let Some((last, _)) = rows.last() else { break };
        after = last.clone();
        let ids: Vec<String> = rows.iter().map(|(id, _)| id.clone()).collect();
        let mut hints = media::type_hints(pool, &ids).await?;
        for (id, doc) in rows {
            let hints = hints.remove(&id).unwrap_or_default();
            let Ok(mut doc) = serde_json::from_value::<ResourceMeta>(doc) else {
                continue;
            };
            // Current: not locked.
            if !media::unfill(&hints, &mut doc) {
                continue;
            }
            // Under the row lock, against the facts as they are then: a fill that landed
            // meanwhile is not taken out.
            let rewritten = crate::changes::rewrite(
                pool,
                &id,
                || async {
                    Ok(media::type_hints(pool, std::slice::from_ref(&id))
                        .await?
                        .remove(&id)
                        .unwrap_or_default())
                },
                |doc, hints| media::unfill(&hints, doc),
            )
            .await?;
            done += u64::from(rewritten);
        }
    }
    if done > 0 {
        tracing::info!(
            cards = done,
            "values their sources' live facts no longer give taken out of cards"
        );
    }
    Ok(done)
}
/// The cards [`refill`] reads at once.
pub const REFILL_BATCH: i64 = 100;

/// Delete keys, links and facts nobody refreshed in time (their deletion regroups as a change
/// would), `batch` rows at a time, oldest expiry first, each batch in a transaction of its own: a
/// mass expiry (a removed source's keys) holds the writers one batch at a time. A batch is the
/// rows picked by their primary key; keys and links first take the write order and the rows of
/// the resources their triggers update, as `record` does.
pub async fn prune(pool: &PgPool, batch: i64) -> Result<u64> {
    let batch = batch.max(1);
    let mut deleted = 0;
    // Each: the oldest expired rows by primary key (three columns, the third empty where the key
    // has two), the resources their triggers update locked in ID order, and their deletion.
    for (pick, lock, delete) in [
        (
            "SELECT resource_id,key,'' FROM resource_key WHERE expires_at<=now() ORDER BY expires_at LIMIT $1",
            Some("SELECT 1 FROM resource WHERE id IN (SELECT unnest($1::text[])) ORDER BY id FOR NO KEY UPDATE"),
            "DELETE FROM resource_key k USING unnest($1::text[],$2::text[]) p(resource_id,key) WHERE k.resource_id=p.resource_id AND k.key=p.key AND k.expires_at<=now()",
        ),
        (
            "SELECT resource_id,link_id,'' FROM derived_link WHERE expires_at<=now() ORDER BY expires_at LIMIT $1",
            Some("SELECT 1 FROM resource WHERE id IN (SELECT l.link_id FROM derived_link l JOIN unnest($1::text[],$2::text[]) p(resource_id,link_id) ON l.resource_id=p.resource_id AND l.link_id=p.link_id WHERE l.key IS NOT NULL) ORDER BY id FOR NO KEY UPDATE"),
            "DELETE FROM derived_link l USING unnest($1::text[],$2::text[]) p(resource_id,link_id) WHERE l.resource_id=p.resource_id AND l.link_id=p.link_id AND l.expires_at<=now()",
        ),
        (
            "SELECT resource_id,name,value FROM resource_fact WHERE expires_at<=now() ORDER BY expires_at LIMIT $1",
            None,
            "DELETE FROM resource_fact f USING unnest($1::text[],$2::text[],$3::text[]) p(resource_id,name,value) WHERE f.resource_id=p.resource_id AND f.name=p.name AND f.value=p.value AND f.expires_at<=now()",
        ),
    ] {
        loop {
            let mut tx = pool.begin().await?;
            if lock.is_some() {
                lock_writers(&mut tx).await?;
            }
            let rows: Vec<(String, String, String)> = sqlx::query_as(pick)
                .bind(batch)
                .fetch_all(&mut *tx)
                .await?;
            if rows.is_empty() {
                break;
            }
            let mut columns: [Vec<String>; 3] = Default::default();
            for (a, b, c) in rows {
                columns[0].push(a);
                columns[1].push(b);
                columns[2].push(c);
            }
            if let Some(lock) = lock {
                sqlx::query(lock)
                    .bind(&columns[0])
                    .bind(&columns[1])
                    .execute(&mut *tx)
                    .await?;
            }
            let mut query = sqlx::query(delete).bind(&columns[0]).bind(&columns[1]);
            if delete.contains("$3") {
                query = query.bind(&columns[2]);
            }
            deleted += query.execute(&mut *tx).await?.rows_affected();
            tx.commit().await?;
        }
    }
    let placed = sqlx::query("DELETE FROM link_release WHERE expires_at<=now()")
        .execute(pool)
        .await?
        .rows_affected();
    Ok(deleted + placed)
}

async fn subject(pool: &PgPool, id: &str) -> Result<Option<Subject>> {
    let row: Option<Value> = sqlx::query_scalar("SELECT jsonb_build_object('id',r.id,'uri',r.uri,'status',r.status,'type',r.type,'doc',r.doc,'first_seen_at',(SELECT min(created_at) FROM reference f WHERE f.resource_id=r.id),'keys',coalesce((SELECT jsonb_agg(jsonb_build_array(k.key,k.source) ORDER BY k.key) FROM resource_key k WHERE k.resource_id=r.id AND k.expires_at>now() AND k.source NOT IN (SELECT source FROM also_on_source_off)),'[]')) FROM resource_document r WHERE r.id=$1 AND NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.alias_id=r.id)")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(Subject {
        id: row["id"].as_str().unwrap_or_default().into(),
        uri: row["uri"].as_str().unwrap_or_default().into(),
        status: row["status"].as_str().unwrap_or_default().into(),
        type_name: row["type"].as_str().map(str::to_owned),
        doc: row["doc"]
            .get("type")
            .and_then(|_| serde_json::from_value(row["doc"].clone()).ok()),
        keys: serde_json::from_value(row["keys"].clone()).unwrap_or_default(),
        first_seen_at: row["first_seen_at"].as_str().and_then(|s| s.parse().ok()),
        candidates: vec![],
    }))
}
/// The links a card may show besides its own (`Subject::candidates`): tagged members first, then
/// the derived links most members name, then by URI. None that is down: a source may ask its
/// service about them.
async fn candidates(pool: &PgPool, id: &str) -> Result<Vec<String>> {
    // Tagged members first, then the derived links most members name.
    Ok(sqlx::query_scalar("WITH owners AS (SELECT $1::text AS id UNION SELECT u.resource_id FROM group_unit g JOIN group_unit u USING(group_id) WHERE g.unit_id=$1 AND g.group_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=u.resource_id)) SELECT uri FROM (SELECT r.uri,0 AS tier,0::bigint AS named FROM owners o JOIN resource r ON r.id=o.id WHERE o.id<>$1 UNION ALL SELECT l.uri,1,count(*) FROM derived_link l JOIN owners o ON o.id=l.resource_id WHERE l.expires_at>now() AND l.source NOT IN (SELECT source FROM also_on_source_off) AND NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=l.link_id) GROUP BY l.uri) x GROUP BY uri ORDER BY min(tier),max(named) DESC,uri LIMIT $2")
        .bind(id)
        .bind(CANDIDATES)
        .fetch_all(pool)
        .await?)
}

/// How far ahead a claimed resource's next attempt moves, so a crashed worker's rows come back.
pub const LEASE: Duration = Duration::from_secs(600);

/// Run the due sources of up to `limit` resources; returns how many were handled.
pub async fn drain(
    pool: &PgPool,
    cx: &Context,
    sources: &[Arc<dyn Source>],
    limit: i64,
) -> Result<usize> {
    drain_leased(pool, cx, sources, limit, LEASE).await
}

/// `drain` with claims held for `lease` (tests use a short one).
pub async fn drain_leased(
    pool: &PgPool,
    cx: &Context,
    sources: &[Arc<dyn Source>],
    limit: i64,
    lease: Duration,
) -> Result<usize> {
    let cfg = &cx.config.also_on;
    // Claimed rows move one lease ahead, so a crashed worker's rows come back. Each row's lease
    // is kept: its run's outcome is written against it, not against the clock. A link that is down
    // is sent to no service: it waits until it is lifted.
    let due: Vec<(String, DateTime<Utc>)> = sqlx::query_as("UPDATE also_on_dirty SET next_attempt_at=now()+make_interval(secs => $2) WHERE resource_id IN (SELECT resource_id FROM also_on_dirty WHERE next_attempt_at<=now() AND NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=resource_id) ORDER BY next_attempt_at,resource_id LIMIT $1 FOR UPDATE SKIP LOCKED) RETURNING resource_id,next_attempt_at")
        .bind(limit)
        .bind(lease.as_secs_f64())
        .fetch_all(pool)
        .await?;
    let handled = due.len();
    let (due, leases): (Vec<String>, Vec<_>) = due.into_iter().unzip();
    // Batched hub lookups for the whole batch first (MusicBrainz URLs, Wikidata items).
    let uris: Vec<String> = sqlx::query_scalar("SELECT uri FROM resource WHERE id=ANY($1)")
        .bind(&due)
        .fetch_all(pool)
        .await?;
    // A link that carries a credential is never sent to another service.
    let uris: Vec<String> = uris
        .into_iter()
        .filter(|uri| !crate::capability::is_capability(uri))
        .collect();
    for source in sources
        .iter()
        .filter(|s| cfg.source_enabled(s.as_ref()) && s.ready(&cx.config))
    {
        // A panicking prefetch costs only its batch (each lookup still asks alone).
        if std::panic::AssertUnwindSafe(source.prefetch(cx, &uris))
            .catch_unwind()
            .await
            .is_err()
        {
            tracing::error!(source = source.id(), "also-on prefetch panicked");
        }
    }
    let work = due.into_iter().zip(leases).map(|(id, lease)| async move {
        let result = one(pool, cx, sources, &id).await;
        (id, lease, result)
    });
    let results = futures_util::stream::iter(work)
        .buffer_unordered(cfg.concurrency.max(1))
        .collect::<Vec<_>>()
        .await;
    // A change saved while a resource was read marked it due again (its lease became now): that
    // mark stands, so the change is read too. So does a regrouping's (`requeue_placed`: the
    // lease moved), and another worker's claim after this lease
    // ran out. The next attempt is written only while the row still holds this run's lease,
    // however long the batch took; the count of failed runs and the error are always written.
    let next = |at: &str| {
        format!("next_attempt_at=CASE WHEN next_attempt_at=$2 THEN {at} ELSE next_attempt_at END")
    };
    for (id, lease, result) in results {
        match result {
            Ok(Some(Next {
                lifetime,
                partial: None,
                failed: None,
            })) => {
                sqlx::query(&format!(
                    "UPDATE also_on_dirty SET attempts=0,last_error=NULL,{} WHERE resource_id=$1",
                    next("now()+$3")
                ))
                .bind(&id)
                .bind(lease)
                .bind(lifetime)
                .execute(pool)
                .await?;
            }
            // A secondary service failed: what the run found is recorded, and the run comes back
            // after a failed run's backoff, so a service that keeps failing is asked less and
            // less often (up to hourly), or after the wait it named when longer; never after the
            // lifetime. After `PARTIAL_RETRIES` such runs in a row the failure is taken to last,
            // and the run comes back after `CAPPED_RETRY` (a day, or the lifetime when shorter).
            // A run with every service answering resets the count.
            Ok(Some(Next {
                lifetime,
                partial: Some(asked),
                failed: None,
            })) => {
                sqlx::query(&format!(
                    "UPDATE also_on_dirty SET attempts=attempts+1,last_error=NULL,{} WHERE resource_id=$1",
                    next("now()+CASE WHEN attempts>=$6 THEN $7 ELSE least($3,make_interval(secs => greatest($5::float8,least($4::float8*power(2,least(attempts,6)),3600)))) END")
                ))
                .bind(&id)
                .bind(lease)
                .bind(lifetime)
                .bind(cfg.retry_secs as f64)
                .bind(asked.as_secs().min(86_400) as f64)
                .bind(PARTIAL_RETRIES)
                .bind(capped(lifetime))
                .execute(pool)
                .await?;
            }
            Ok(None) => {
                sqlx::query(
                    "DELETE FROM also_on_dirty WHERE resource_id=$1 AND next_attempt_at=$2",
                )
                .bind(&id)
                .bind(lease)
                .execute(pool)
                .await?;
            }
            // A source failed: what the others found is recorded, the failed one's rows stay, and
            // the run comes back after a failed run's backoff, or after the wait a service named
            // when longer. After `PARTIAL_RETRIES` such runs in a row (a source that fails for
            // good: a refused request, a wall) it comes back after `CAPPED_RETRY`, as one that
            // keeps missing a secondary service does.
            Ok(Some(Next {
                lifetime,
                failed: Some(error),
                ..
            })) => failed_run(pool, cfg, &id, lease, &error, Some(capped(lifetime))).await?,
            // The run could not be done at all (a database error): it is retried with backoff.
            Err(error) => failed_run(pool, cfg, &id, lease, &error, None).await?,
        }
    }
    Ok(handled)
}
/// Writes a failed run's outcome for `id` against its `lease` (`drain_leased`): the error's
/// class, one more failed run, and the next attempt after the backoff (`also_on_retry_secs`
/// doubling to an hour, or the wait the error names when longer), or after `capped` (the
/// lifetime held to [`CAPPED_RETRY`]) once [`PARTIAL_RETRIES`] failed runs came before this one.
async fn failed_run(
    pool: &PgPool,
    cfg: &AlsoOnConfig,
    id: &str,
    lease: DateTime<Utc>,
    error: &anyhow::Error,
    capped: Option<chrono::Duration>,
) -> Result<()> {
    tracing::warn!(resource=%id, kind=crate::resolver::error_class(error), "also-on lookup will retry");
    // A service that said how long to wait is waited for at least that long.
    let asked = error
        .downcast_ref::<crate::resolver::RetryLater>()
        .map_or(0, |r| r.seconds.min(86_400)) as f64;
    sqlx::query("UPDATE also_on_dirty SET attempts=attempts+1,last_error=$3,next_attempt_at=CASE WHEN next_attempt_at=$2 THEN now()+CASE WHEN attempts>=$6 AND $7::interval IS NOT NULL THEN $7::interval ELSE make_interval(secs => greatest($5::float8,least($4::float8*power(2,least(attempts,6)),3600))) END ELSE next_attempt_at END WHERE resource_id=$1")
        .bind(id)
        .bind(lease)
        .bind(crate::resolver::error_class(error))
        .bind(cfg.retry_secs as f64)
        .bind(asked)
        .bind(PARTIAL_RETRIES)
        .bind(capped)
        .execute(pool)
        .await?;
    Ok(())
}
/// How many runs in a row a failing source or secondary service brings back early (after the
/// backoff of a failed run, which reaches an hour at the fifth): after them the failure is taken
/// to last, and the card runs again after [`CAPPED_RETRY`].
pub const PARTIAL_RETRIES: i32 = 6;
/// When a card whose failures reached [`PARTIAL_RETRIES`] runs again: after a day, or its
/// sources' lifetime when shorter. A failure that lasts costs a run a day; an outage that ends
/// is over for the card within a day, long before any of its rows (kept twice the lifetime)
/// can expire.
pub const CAPPED_RETRY: Duration = Duration::from_secs(86_400);
/// [`CAPPED_RETRY`], or `lifetime` when shorter.
fn capped(lifetime: chrono::Duration) -> chrono::Duration {
    chrono::Duration::from_std(CAPPED_RETRY).map_or(lifetime, |cap| lifetime.min(cap))
}
/// When a resource's next also-on run is due.
struct Next {
    /// The shortest lifetime among the sources that ran.
    lifetime: chrono::Duration,
    /// A secondary service failed in this run: the longest wait one named (zero when none).
    partial: Option<Duration>,
    /// A source failed: the run is retried (its rows stay, as it recorded nothing).
    failed: Option<anyhow::Error>,
}

/// The sources that hold rows of `resource_id`, in every table `record` writes (keys, derived
/// links, facts, places among releases), whatever their expiry and whether the source is on; a
/// source that confirms a recording of the resource's catalogue card (`via`, `record`) holds that.
async fn stored_sources(
    pool: &PgPool,
    resource_id: &str,
) -> Result<std::collections::HashSet<String>> {
    Ok(sqlx::query_scalar::<_, String>("SELECT source FROM resource_key WHERE resource_id=$1 UNION SELECT via FROM resource_key WHERE resource_id=$1 AND source='catalogue' AND via<>'catalogue' UNION SELECT source FROM derived_link WHERE resource_id=$1 UNION SELECT source FROM resource_fact WHERE resource_id=$1 UNION SELECT source FROM link_release WHERE resource_id=$1")
        .bind(resource_id)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect())
}

/// One resource: every enabled source that applies runs; each success replaces its rows. Ok
/// with when the next run is due (`Next::failed` when any source failed: the others' results are
/// kept), Ok(None) when no source applies, Err when the run itself could not be done (a database
/// error). A source whose service refuses the operator's credentials
/// (`client_credentials::refused`) is passed over as one that is not ready: its rows stay.
async fn one(
    pool: &PgPool,
    cx: &Context,
    sources: &[Arc<dyn Source>],
    id: &str,
) -> Result<Option<Next>> {
    let Some(mut subject) = subject(pool, id).await? else {
        return Ok(None);
    };
    let cfg = &cx.config.also_on;
    // A social post found gone gets no lookups: nothing is derived from it (an archived copy
    // included), and what was is deleted.
    let gone = subject
        .doc
        .as_ref()
        .is_some_and(crate::changes::gone_social);
    // Nor does a link that carries a credential: no other service is ever sent it.
    let withheld = crate::capability::is_capability(&subject.uri);
    let mut next: Option<Duration> = None;
    let mut partial: Option<Duration> = None;
    let mut failed = None;
    let mut reread = false;
    // The sources holding rows of this resource (`stored_sources`): read once for every source
    // in a row that asks, and again after a lookup, which takes long enough for another run to
    // have recorded meanwhile. Rows this run takes over from another source only leave that
    // source listed, and clearing a source that holds nothing changes nothing.
    let mut stored: Option<std::collections::HashSet<String>> = None;
    // In registry order: each source sees the keys the ones before it found in this run (a
    // barcode MusicBrainz names, then the services looked up by it).
    for source in sources
        .iter()
        .filter(|s| cfg.source_enabled(s.as_ref()) && s.ready(&cx.config))
    {
        if gone || withheld || !source.applies(&subject) {
            // It read the resource before (a key it starts from is gone): its rows go too.
            if stored.is_none() {
                stored = Some(stored_sources(pool, id).await?);
            }
            let had = stored.as_ref().is_some_and(|s| s.contains(source.id()));
            if had {
                record(pool, id, source.id(), Found::default(), source.ttl(), cfg)
                    .await
                    .with_context(|| format!("clear {}", source.id()))?;
            }
            continue;
        }
        if source.reads_candidates() {
            subject.candidates = candidates(pool, id).await?;
        }
        // A source that panics (a parser meeting an answer of a shape it doesn't expect) fails
        // this run like an error: the others' results are kept and the worker goes on.
        let lookup = std::panic::AssertUnwindSafe(source.lookup(cx, &subject))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                tracing::error!(resource = %id, source = source.id(), "also-on lookup panicked");
                Err(anyhow::anyhow!("lookup panicked"))
            });
        stored = None;
        match lookup {
            Ok(found) => {
                reread |= found.reread;
                // A secondary service failed: this run's results stand, and the run comes back
                // early (`drain` sets when).
                if let Some(asked) = found.retry_after {
                    partial = Some(partial.map_or(asked, |p| p.max(asked)));
                }
                let lifetime = source.ttl();
                check_key_forms(source.as_ref(), &found);
                // Nothing found replaces nothing unless the source holds rows: only then is
                // there anything to clear, and a transaction with its locks to take.
                let nothing = found.keys.is_empty()
                    && found.links.is_empty()
                    && found.facts.is_empty()
                    && found.editions.is_empty();
                let clears = if nothing {
                    let held = stored_sources(pool, id).await?;
                    let clears = held.contains(source.id());
                    stored = Some(held);
                    clears
                } else {
                    true
                };
                if clears {
                    record(pool, id, source.id(), found, source.ttl(), cfg)
                        .await
                        .with_context(|| format!("record {}", source.id()))?;
                }
                next = Some(next.map_or(lifetime, |n| n.min(lifetime)));
                subject.keys = sqlx::query_as("SELECT key,source FROM resource_key WHERE resource_id=$1 AND expires_at>now() AND source NOT IN (SELECT source FROM also_on_source_off) ORDER BY key")
                    .bind(id)
                    .fetch_all(pool)
                    .await?;
            }
            // A service that refuses the operator's credentials: its source is not ready, as one
            // without credentials. Its rows stay, and the run neither fails nor comes back early
            // for it (the refusal is logged and counted where it is met, `client_credentials`):
            // the card's sources are asked again at their lifetime, this one too.
            Err(error) if client_credentials::refused(&error) => {
                tracing::debug!(resource = %id, source = source.id(), "also-on source passed over: its credentials are refused");
                let lifetime = source.ttl();
                next = Some(next.map_or(lifetime, |n| n.min(lifetime)));
            }
            Err(error) => {
                let lifetime = source.ttl();
                next = Some(next.map_or(lifetime, |n| n.min(lifetime)));
                // The longest wait any failing source asked for sets the retry.
                let wait = |e: &anyhow::Error| {
                    e.downcast_ref::<crate::resolver::RetryLater>()
                        .map_or(0, |r| r.seconds)
                };
                let error = error.context(format!("source {}", source.id()));
                failed = match failed.take() {
                    Some(prev) if wait(&prev) > wait(&error) => Some(prev),
                    _ => Some(error),
                };
            }
        }
    }
    if reread {
        sqlx::query("UPDATE resource SET next_attempt_at=now(),refresh_at=now(),priority_at=coalesce(priority_at,now()) WHERE id=$1 AND NOT final AND NOT dead_letter")
            .bind(id)
            .execute(pool)
            .await?;
    }
    Ok(next.map(|n| Next {
        lifetime: chrono::Duration::from_std(n).unwrap_or(chrono::Duration::days(30)),
        partial,
        failed,
    }))
}

/// The worker: drains due resources until shutdown, pausing when nothing is due.
pub async fn run(
    pool: PgPool,
    cx: Context,
    sources: Vec<Arc<dyn Source>>,
    mut shutdown: watch::Receiver<bool>,
) {
    if !cx.config.also_on.enabled || sources.is_empty() {
        return;
    }
    loop {
        // Up to 100 resources a tick, so their hub lookups batch.
        let handled = tokio::select! { _=shutdown.changed()=>break, result=drain(&pool,&cx,&sources,100)=>result };
        crate::telemetry::background_pass("also_on", &handled);
        match handled {
            Ok(100) => continue,
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    kind = crate::resolver::error_class(&error),
                    "also-on worker will retry"
                )
            }
        }
        tokio::select! { _=shutdown.changed()=>break, _=tokio::time::sleep(Duration::from_secs(5))=>{} }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key form a source lists (`Source::key_forms`) is a key as it is stored, left as it is
    /// by `normal_key` (its validity is `api`'s `every_key_form_searches_back`), so the debug
    /// build's check (`check_key_forms`) and a search see it as written. A search asks the
    /// sources in turn for the key a `key=` names (`lookups::search_key`) and takes the first
    /// answer: any source's `search_key` that answers for a form answers with the key unchanged,
    /// whichever source lists it, so no order of the registry hides a recorded key.
    #[test]
    fn every_key_form_is_stored_and_searched_as_written() {
        let sources = registered();
        for source in sources {
            let id = source.id();
            for (namespace, example) in source.key_forms() {
                let key = format!("{namespace}:{example}");
                assert_eq!(
                    normal_key(&key).as_deref(),
                    Some(key.as_str()),
                    "{id}: {key}"
                );
                let (first, rest) = key.split_once(':').expect("a key has a namespace");
                for other in sources {
                    if let Some(searched) = other.search_key(first, rest) {
                        assert_eq!(
                            searched,
                            key,
                            "{} searches {id}'s {key} as another",
                            other.id()
                        );
                    }
                }
            }
        }
    }

    /// Each also-on source and lookup family has its page in docs/sources, listed in the index
    /// there: a family's sources their family's page, an official source's also-on half that
    /// source's.
    #[test]
    fn each_source_and_family_has_its_page() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/sources");
        let index = std::fs::read_to_string(dir.join("README.md")).unwrap();
        let listed = |page: &str| {
            assert!(
                dir.join(format!("{page}.md")).exists(),
                "docs/sources/{page}.md"
            );
            assert!(
                index.contains(&format!("[`{page}`]({page}.md")),
                "docs/sources/README.md lacks {page}"
            );
        };
        let mut in_families = std::collections::BTreeSet::new();
        for family in crate::lookups::FAMILIES {
            listed(family.name());
            in_families.extend(family.sources().iter().map(|s| s.id()));
        }
        for source in registry() {
            if !in_families.contains(source.id()) {
                listed(source.page());
            }
        }
    }
}
