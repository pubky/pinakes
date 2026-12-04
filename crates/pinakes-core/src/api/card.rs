//! The card every route returns, and the types its fields hold.
use super::*;

/// The one card every route returns for a resource or an occurrence. Absent values are null,
/// never "".
#[derive(Serialize, ToSchema)]
pub struct Card {
    pub id: String,
    pub uri: String,
    pub status: String,
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    /// The type's ancestors, root first (`["Thing", "Event", "MusicEvent"]`): a search for
    /// `type=Event` matches this card when `Event` is among them.
    pub type_path: Vec<String>,
    /// Plain text, entity-decoded: escape it before rendering it as HTML.
    pub name: Option<String>,
    /// Plain text, entity-decoded: escape it before rendering it as HTML.
    pub description: Option<String>,
    pub image: Option<String>,
    /// Audio a client can play with one player for every kind: a podcast episode's enclosure,
    /// or a recording's public preview (`preview: true`). Only public, direct links, never
    /// signed, expiring or behind a login (docs/api.md, Stream). Absent when the card has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<model::Stream>,
    /// The frame a client may load, sandboxed, to show the link as its own site does
    /// (docs/api.md, Embed): a service's player, a social post, a map, slides. From the link
    /// itself for the services Pinakes knows, else from the page's oEmbed answer or its own player
    /// tags. Null when there is none, and on a card whose link is gone (`missing`).
    pub embed: Option<crate::embed::Embed>,
    /// On a social post's card (`SocialMediaPosting` and its kinds): the post as its network's
    /// own embed shows it (docs/api.md, Post): network, author, text with its links, photos and
    /// videos, the quoted post and counts. Every image and video it names is on the network's
    /// servers. Absent on every other card, on a post Pinakes could not read (a blocked card) and
    /// on one found gone (`missing`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post: Option<crate::post::Post>,
    /// On a podcast show's card (`PodcastSeries`, status `ok`): its latest episodes that have a
    /// `stream`, newest first, at most 5, each as `GET /v1/resources/{id}/episodes` lists it (its
    /// group's list when it has none of its own: an Apple Podcasts or Spotify show grouped with
    /// its feed). Read from the list the show's last read stored, never from the feed. Absent
    /// on every other card and on a show without one (docs/api.md, Episodes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episodes: Option<Vec<crate::episodes::Episode>>,
    /// The publishing site: the app for `pubky://` objects (e.g. `loopky`); the service a
    /// link's URL names (`Apple Music`, `Wikipedia (de)`, `MusicBrainz`, `Wikidata`,
    /// `OpenStreetMap`); else the name of the source that reads it (`X`, `EUR-Lex`); else the
    /// site name the page gives (`og:site_name`, `application-name`); else the host without
    /// `www.`. Never a name Pinakes made up. Plain text, like every text field.
    pub site: Option<String>,
    pub point: Option<model::Point>,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub group: Option<GroupRef>,
    /// The same thing elsewhere: the other members of its group (tagged links, with their ID),
    /// then derived links nobody tagged (`derived: true`), by service name; one per service, and
    /// never another link on the card's own service. Of a recording's or an album's links, the one
    /// on the card's own release, else on the original edition (docs/api.md, Also on). At most 8
    /// on a search, lookup or group card, 256 on a resource read. A hint: every member keeps its
    /// own card.
    pub also_on: Vec<AlsoOn>,
    /// The links people referenced on Pubky that resolve to this card: its own `uri` and its
    /// `aliases` that carry references (the 31 most recently referenced), most referenced first
    /// (counted up to 1,000 each, then by URI), at most 5, normalized as every URI is. A typed
    /// card's `uri` is often not a link anyone wrote (`btc:block/…`, `isbn:…`): ask Nexus by
    /// these to find the tags (docs/api.md, Card). An occurrence's are its feed's.
    /// A gone social post's are its own link's alone.
    /// Empty when nothing references the card.
    pub refs: Vec<String>,
    /// How many public collection posts hold the card's link, its own or one of its aliases' (the
    /// 31 most recently collected), each once, counted up to 1,000 (`1000`: 1,000 or more); 0
    /// when none does. The collections are
    /// `GET /v1/resources/{id}/collections` (docs/api.md, Collections). An occurrence's are its
    /// feed's.
    pub collections: i64,
    /// The clients that open a Pubky app's object, from the app's profile (docs/pubky-apps.md).
    /// On a card whose link is not a web page (`btc:`, `uniprot:`, ...), the web page its source
    /// reads it from, named by its site. Empty for every other card.
    pub open_in: Vec<model::OpenIn>,
    /// OpenStreetMap cards, events placed at an OSM venue and events whose zone was derived from
    /// coordinates: the ODbL attribution to display with the card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
    /// Where `image` and `description` came from when Pinakes added them from another source
    /// than the link itself (a MusicBrainz card's Wikipedia or Wikidata text, its Commons image,
    /// or an album's front cover from the Cover Art Archive; a Wikidata item's card's Commons
    /// image; a film's or series' poster or overview from TMDB): one credit per such field, with
    /// its source page and, when it has them, its author and licence (a cover and TMDB's values
    /// have neither: both are null), to show with the value (docs/api.md, Credits; a value
    /// credited to `tmdb` also with TMDB's logo and notice, `/v1/info` `attributions`). Also
    /// MusicBrainz's credit of its genres and ratings where they show: a MusicBrainz catalogue
    /// card's `labels`, and on a read a MusicBrainz page's `genre` and `rating` facts. At most
    /// 5; `[]` when none. A field without a credit came from the link itself.
    pub credits: Vec<model::Credit>,
    /// For a calendar occurrence: which feed instance this card is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<OccurrenceKey>,
    /// On an event card: other events that are possibly the same one, best first (the rule:
    /// "Possibly the same event" in docs/api.md); on an app's store card, other store cards that
    /// are possibly the same app ("Possibly the same app"); on a MusicRecording card, other
    /// recordings that are possibly the same one ("Possibly the same recording"). Up to three on
    /// a search, lookup or group card and up to ten on a resource read. A hint only: never a
    /// group, never counted, and never a member of this card's own group. Absent on other cards,
    /// and on a kind's cards when its hint is off (`[event] same_event_hint` for events and apps,
    /// `[groups] same_recording_hint`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maybe_same: Option<Vec<SameEvent>>,
    /// On a `related` search row only: why it is listed, from what its rank counted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub because: Option<Because>,
    /// On a search row, and on a card built from a catalogue card: the labels the catalogue gives
    /// it, as valid tag labels. Kept apart from people's tags, which Nexus serves for the card's
    /// `uri` and `refs`; a client may offer them as suggested tags. `[]` when the card has none.
    /// Absent on other cards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    /// The catalogue the card is built from (`labels` and `from` show only while it is on).
    #[serde(skip)]
    #[schema(ignore)]
    pub catalogue: Option<String>,
}
/// Why a `related` row is listed: the resource's taggers who also referenced it.
#[derive(Clone, Serialize, ToSchema)]
pub struct Because {
    /// How many of the resource's sampled taggers referenced this row (with `collapse=group`,
    /// its group's members together, each tagger once): the count the row is ranked by.
    pub shared: i64,
    /// Up to three of them (Pubky public keys), those who tagged the resource most recently
    /// first. Ask Nexus for their names and tags.
    pub taggers: Vec<String>,
}
/// Another event, app or recording that is possibly the same one. An event: it starts together
/// with this one, near it (or, when either has no place, at the same venue or under the same
/// organizer), under a similar name, on another page. On an app's store card: another store card
/// with the same website host and name (`start` is null, `score` 1). A recording: the same title
/// and first artist, and a length within 3 s when both are known, on another page, with no key
/// that joins them.
#[derive(Clone, Serialize, ToSchema)]
pub struct SameEvent {
    /// Its card's ID (a feed's, for an occurrence).
    pub id: String,
    /// Its page: the occurrence's own page, or the feed's or event's link (for a feed read from a
    /// service's API, that service's page); a recording's link.
    pub uri: String,
    pub site: Option<String>,
    /// An event's start; null for an app and a recording.
    pub start: Option<DateTime<Utc>>,
    /// An event: how alike the two names are, from 0.5 to 1 (pg_trgm similarity of the normalised
    /// names). An app: 1. A recording: 1 when both lengths are known and within 3 s, 0.7 when one
    /// is unknown.
    pub score: f64,
}
/// The group this card is in (its other members are in `also_on`). Nothing is merged; every
/// member keeps its own card.
#[derive(Serialize, ToSchema)]
pub struct GroupRef {
    pub id: String,
    /// Members in the group, this one included.
    pub size: i64,
}
/// One entry of a card's `also_on`: a tagged member of its group (with `id`) or a derived link.
#[derive(Serialize, ToSchema)]
pub struct AlsoOn {
    /// A tagged member's resource ID; absent on a derived link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub uri: String,
    /// An exact, non-derived member's referenced links, selected and ordered as its card's
    /// `refs` (at most 5). Omitted when empty or just `uri`; absent on derived and maybe links.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(max_items = 5)]
    pub refs: Vec<String>,
    /// The service: a member's site as its card names it, a derived link's service name.
    pub site: Option<String>,
    /// A link nobody tagged, found by a source: never fetched, counted or ranked.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub derived: bool,
    /// For a derived link: the hub or service it came through (`musicbrainz`, `wikidata`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// For a derived link, a qualifier (`archived`, `work`, `source`, `submitted`, `published`,
    /// `pdf`), or `maybe`: possibly the same thing, a match by metadata (artist, title, length)
    /// or another publisher's record naming it, never by the thing's own exact ID; it joins no
    /// group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// For a derived link, a time that belongs to it (an archived copy's capture).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<Utc>>,
    /// The frame that shows this link (docs/api.md, Embed), as on a card: from the link itself,
    /// else, for a tagged member, the one its own card stores. Null when there is none.
    pub embed: Option<crate::embed::Embed>,
}
#[derive(Serialize, ToSchema)]
pub struct OccurrenceKey {
    pub feed_id: String,
    /// The feed's URI: the link people tagged. To combine with Nexus, send this, not the card's
    /// own `uri` (the occurrence's URL, which nobody tagged).
    pub feed_uri: String,
    pub uid: String,
    pub recurrence_id: Option<String>,
    /// The instance's lifecycle: `scheduled`, `cancelled`, `postponed`, `rescheduled` or
    /// `moved_online`. The card's own `status` is the feed's fetch health.
    pub status: String,
}
/// `GET /v1/resources/{id}`, `GET /v1/resources/by-uri` and `POST /v1/resolve`: the card with
/// the resource's further fields, one flat object (`api_shape` 2 in `/v1/info`).
#[derive(Serialize, ToSchema)]
pub struct ResourceDetail {
    #[serde(flatten)]
    pub card: Card,
    #[serde(flatten)]
    pub details: Details,
}
/// The fields a resource read adds to the card.
#[derive(Serialize, ToSchema)]
pub struct Details {
    pub category: Option<String>,
    #[schema(value_type = Option<Object>)]
    pub address: Option<Value>,
    pub bbox: Option<[f64; 4]>,
    pub tz: Option<String>,
    pub all_day: Option<bool>,
    pub event_status: Option<String>,
    pub attendance: Option<String>,
    pub venue: Option<VenueRef>,
    pub organizer: Option<OrganizerRef>,
    /// Where the card's metadata came from when it is not the page itself: the official API
    /// that answered (docs/sources).
    pub from: Option<String>,
    /// The fields that API names for the object, or a Pubky app profile's facts, or a
    /// MusicBrainz page's own (`artist`, `duration` in seconds, `genre`, `disambiguation`, an
    /// artist's `country_code`, an album's `release_type`, …; docs/api.md), or a YouTube or Vimeo
    /// video's (a label upload's `artist`, else the channel as `author`; `duration`), then the
    /// facts the also-on sources read for it (such as a music link's `isrc`, `upc` and `mbid`;
    /// each source's page in docs/sources lists its own), by name; several values are joined
    /// with "; ". `null` when there are none.
    #[schema(value_type = Option<Object>)]
    pub facts: Option<std::collections::BTreeMap<String, String>>,
    /// The objects the card points at, each with its own card (docs/api.md, Related objects): a
    /// Bitcoin transaction's block, inputs and outputs; a block's previous and next block and
    /// coinbase transaction; an address's latest transactions; a Lightning node's biggest
    /// channels and their peers; a channel's nodes and funding transaction; a podcast episode's
    /// show (`show`). Each is `{rel, uri, name?, amount_sat?, at?}`; `uri` is a root
    /// `POST /v1/resolve` reads, or null for an input or output without an address (`name` says
    /// what it is). At most 10 of a `rel`, read with the card; `[]` on every other card.
    pub related: Vec<model::Related>,
    /// How many entries of a `rel` there are when `related` lists fewer of them
    /// (`{"input": 400}`); null when it lists them all.
    #[schema(value_type = Option<Object>)]
    pub related_total: Option<std::collections::BTreeMap<String, u64>>,
    /// The public identifiers this resource is keyed by, as `GET /v1/search?key=` takes them
    /// (`isrc:…`, `upc:…`, `doi:…`, `isbn:…`, `mb:recording:…`, `wikidata:Q…`, `osm:node/…`):
    /// the keys its sources vouch for, sorted; `[]` when there are none.
    pub keys: Vec<String>,
    /// Other spellings of this link that resolve to it (its aliases), by URI, at most 50. A
    /// page's own claims (`url`, `@id`, `sameAs`, canonical links) are not aliases and are not
    /// listed. The card's `uri` is the canonical one: an alias is answered with its root's card.
    /// A gone social post lists none: a spelling's link can carry the post's title.
    pub aliases: Vec<String>,
    pub updated_at: Option<DateTime<Utc>>,
    /// On an OpenStreetMap place whose name changed to an unrelated one (another business moved
    /// in under the same OSM object): the places it was, oldest first, each with when it was
    /// replaced and how many references the link got before that (those belong to that place).
    /// Absent on every other card (docs/api.md, Places).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced: Option<Vec<Replaced>>,
}
/// A place an OpenStreetMap object was before an unrelated name replaced its own.
#[derive(Serialize, ToSchema)]
pub struct Replaced {
    pub name: String,
    /// Its OSM `key/value` category.
    pub category: Option<String>,
    /// When the new name replaced it.
    pub until: DateTime<Utc>,
    /// The references the link got before `until`.
    pub references: i64,
}
#[derive(Serialize, ToSchema)]
pub struct OrganizerRef {
    pub name: Option<String>,
    pub url: Option<String>,
}
#[derive(Serialize, ToSchema)]
pub struct VenueRef {
    pub name: Option<String>,
    pub id: Option<String>,
}
