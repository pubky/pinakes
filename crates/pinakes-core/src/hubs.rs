//! Exact hub lookups for "also on": MusicBrainz and Wikidata.
//!
//! A hub answers one exact question (this URL, this MBID, this Q-id, this external ID) and never
//! a fuzzy one: no title or name matching. Each lookup is a pure parser over a recorded or live
//! response plus a thin fetch through [`Egress`], so the per-host budgets (MusicBrainz 1/s,
//! Wikimedia 200/min) and the egress policy apply. A missing object is `Ok(None)`; a busy or
//! rate-limited hub is a [`RetryLater`] error, so the caller keeps its previous rows.
//!
//! The join keys a source records come from [`key`]: `mb:recording:{mbid}`,
//! `mb:release:{mbid}`, `mb:release-group:{mbid}`, `mb:artist:{mbid}` and `wikidata:{Q-id}`.
pub use crate::links::{mbid, qid, MbKind};
use crate::resolver::{
    egress::{Egress, FetchOptions, Fetched},
    RetryLater,
};
use anyhow::{bail, Result};
use serde_json::Value;
use std::collections::BTreeMap;

/// Join keys, built only from validated identifiers.
pub mod key {
    use super::MbKind;
    /// `mb:{kind}:{mbid}` for a canonical (lower-case, hyphenated) MBID.
    pub fn mb(kind: MbKind, mbid: &str) -> Option<String> {
        super::mbid(mbid).map(|m| format!("mb:{}:{m}", kind.as_str()))
    }
    /// `wikidata:{Q-id}` for an item ID (`Q` and digits, no leading zero).
    pub fn wikidata(qid: &str) -> Option<String> {
        super::qid(qid).map(|q| format!("wikidata:{q}"))
    }
}

/// A hub's 410: what was asked for is gone for good. An error like any other unexpected status
/// for every caller ("… answered 410"); the music enrichment alone reads it as a 404
/// (`music_enrichment`).
#[derive(Clone, Copy, Debug)]
pub struct Gone {
    pub hub: &'static str,
}
impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} answered 410", self.hub)
    }
}
impl std::error::Error for Gone {}

/// A hub's answer as JSON: `None` for 404, a retry for 503 (and other 5xx) and for an API error
/// Wikidata sends with 200 (`ratelimited`, `maxlag`; an unknown ID is an answer), [`Gone`] for
/// 410, an error for anything else that is not 200 JSON. A 429 never reaches it: the egress
/// answers it as a retry under its own class (`http_4xx`) with the hub's wait.
fn json(fetched: &Fetched, hub: &'static str) -> Result<Option<Value>> {
    let busy = || -> anyhow::Error {
        RetryLater {
            class: if hub == "musicbrainz" {
                "musicbrainz_busy"
            } else {
                "wikidata_busy"
            },
            seconds: crate::resolver::busy_wait(fetched.retry_after_secs),
        }
        .into()
    };
    match fetched.status {
        200 => {
            let v: Value = serde_json::from_slice(&fetched.body)?;
            match v["error"]["code"].as_str() {
                Some(code) if hub == "wikidata" && code != "no-such-entity" => Err(busy()),
                _ => Ok(Some(v)),
            }
        }
        404 => Ok(None),
        410 => Err(Gone { hub }.into()),
        status if crate::resolver::busy_status(status) => Err(busy()),
        status => bail!("{hub} answered {status}"),
    }
}
/// The body cap of a hub's answer (`limits.hub_body_bytes`): a much-edited Wikidata item carries
/// megabytes of claims (Signal's is 2.6 MB), and so does a MusicBrainz artist or release with very
/// many URL relations, above the egress default of 1 MB.
pub fn body_cap(egress: &Egress) -> usize {
    egress.config().hub_body_bytes
}
/// The default of `limits.hub_body_bytes`.
pub const DEFAULT_BODY_CAP: usize = 8 * 1024 * 1024;
fn options(egress: &Egress, hub: &str) -> FetchOptions {
    FetchOptions {
        accept: Some("application/json".into()),
        body_cap: matches!(hub, "wikidata" | "musicbrainz").then(|| body_cap(egress)),
        ..Default::default()
    }
}
async fn get(egress: &Egress, url: &str, hub: &'static str) -> Result<Option<Value>> {
    // Shared flights and a short cache (`limits.discovery_cache_secs`): two sources asking the
    // same thing ask once.
    let fetched = egress
        .discover(url, &options(egress, hub), egress.config().discovery_secs)
        .await?;
    let answer = json(&fetched, hub);
    // A busy answer (Wikidata's `maxlag` comes with 200) is no answer to keep for an hour: the
    // next ask fetches again.
    if answer
        .as_ref()
        .err()
        .is_some_and(|e| e.downcast_ref::<RetryLater>().is_some())
    {
        egress
            .shorten_discovery(url, &options(egress, hub), 1)
            .await?;
    }
    answer
}
/// Cache `body` (status 200, JSON) or a 404 as the answer to `url`, a lookup a batch covered.
async fn seed(egress: &Egress, url: &str, hub: &str, answer: Option<&Value>) -> Result<()> {
    let fetched = Fetched {
        permanent_redirect: false,
        truncated: false,
        validators: Default::default(),
        url: url::Url::parse(url)?,
        status: if answer.is_some() { 200 } else { 404 },
        retry_after_secs: 60,
        location: None,
        content_type: "application/json".into(),
        body: serde_json::to_vec(answer.unwrap_or(&serde_json::json!({"error": "Not Found"})))?,
        charset: None,
    };
    egress
        .seed(
            url,
            &options(egress, hub),
            egress.config().discovery_secs,
            fetched,
        )
        .await
}

pub mod musicbrainz {
    //! MusicBrainz `ws/2`: what a URL is linked to, and an entity's URL relations, ISRCs and
    //! barcode.
    use super::*;

    /// The public web service; `[also_on.sources.musicbrainz] base_url` names a mirror instead.
    pub const BASE: &str = "https://musicbrainz.org/ws/2";

    /// One URL relation of an entity: the relation type (`free streaming`, `streaming`,
    /// `purchase for download`, `discogs`, …) and the URL.
    #[derive(Clone, Debug, PartialEq)]
    pub struct UrlRelation {
        pub kind: String,
        pub url: String,
    }
    /// A MusicBrainz entity as a source needs it.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Entity {
        pub kind: MbKind,
        pub mbid: String,
        pub title: Option<String>,
        /// Current URL relations (ended ones are left out), in the hub's order.
        pub urls: Vec<UrlRelation>,
        /// Recordings: their ISRCs (an attribute, never a key).
        pub isrcs: Vec<String>,
        /// Releases: the barcode (UPC/EAN), an attribute.
        pub barcode: Option<String>,
        /// Releases: their release group.
        pub release_group: Option<String>,
        /// The artist credit as MusicBrainz writes it ("A feat. B").
        pub artist: Option<String>,
        /// The MBIDs of the artists in the credit, in its order (each once).
        pub artist_ids: Vec<String>,
        /// Recordings: the disambiguation comment ("live, 2008-06-01: Wembley"), when there is
        /// one; MusicBrainz keeps a live recording's title bare and says so here.
        pub disambiguation: Option<String>,
        /// Recordings: whether it is a video.
        pub video: bool,
        /// Recordings: the length in milliseconds.
        pub length_ms: Option<u64>,
        /// Artists: `Person`, `Group`, `Orchestra`, `Choir`, `Character` or `Other`.
        pub artist_type: Option<String>,
        /// What MusicBrainz says about the entity beyond its links ([`About`]).
        pub about: About,
    }
    /// What MusicBrainz says about an entity in the same answer: plain text and codes as it
    /// gives them, each checked for its form and left out otherwise.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct About {
        /// The comment that tells it from others of the same name ("frenchcore artist").
        pub disambiguation: Option<String>,
        /// Artists: the ISO 3166-1 code of their country (`NL`), and their area's name.
        pub country: Option<String>,
        pub area: Option<String>,
        /// Its genres with their vote counts (`inc=genres`), each name once with its highest
        /// count, by name.
        pub genres: Vec<(String, u64)>,
        /// Artists: the begin and end of their life span, `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
        pub begin: Option<String>,
        pub end: Option<String>,
        /// Release groups: the primary type (`Album`, `Single`, `EP`, …).
        pub release_type: Option<String>,
        /// Release groups and recordings: the date of the first release, as `begin`.
        pub first_release_date: Option<String>,
        /// Release groups, recordings and artists: their rating on MusicBrainz (`inc=ratings`).
        /// A release has none of its own (its answer nests its release group's, which is not
        /// read as the release's).
        pub rating: Option<Rating>,
        /// Releases: whether the Cover Art Archive holds a front cover for it that it shows
        /// (`cover-art-archive`: `front`, and not `darkened`).
        pub cover_art_front: bool,
    }
    /// A MusicBrainz rating: the average of its users' votes, 0 to 5, and how many voted.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Rating {
        pub value: f64,
        pub votes: u64,
    }
    /// An entity's `rating` object: `None` when nobody voted (MusicBrainz then gives a `null`
    /// value and a count of 0) or the value is missing or not within 0 to 5.
    fn rating(v: &Value) -> Option<Rating> {
        let votes = v["votes-count"].as_u64().filter(|n| *n >= 1)?;
        let value = v["value"]
            .as_f64()
            .filter(|x| x.is_finite() && (0.0..=5.0).contains(x))?;
        Some(Rating { value, votes })
    }
    /// A partial date as MusicBrainz writes it: `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
    fn date(v: &Value) -> Option<String> {
        let s = v.as_str()?;
        let parts: Vec<&str> = s.split('-').collect();
        let digits = |p: &str, n: usize| p.len() == n && p.bytes().all(|b| b.is_ascii_digit());
        let ok = match parts.as_slice() {
            [y] => digits(y, 4),
            [y, m] => digits(y, 4) && digits(m, 2),
            [y, m, d] => digits(y, 4) && digits(m, 2) && digits(d, 2),
            _ => false,
        };
        ok.then(|| s.to_owned())
    }
    /// A short plain-text value: trimmed, not empty, without control characters.
    fn text(v: &Value) -> Option<String> {
        let s = v.as_str()?.trim();
        (!s.is_empty() && !s.chars().any(char::is_control)).then(|| s.to_owned())
    }
    fn about(kind: MbKind, v: &Value) -> About {
        let artist = kind == MbKind::Artist;
        let mut genres: BTreeMap<String, u64> = BTreeMap::new();
        for (name, count) in v["genres"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| Some((text(&g["name"])?, g["count"].as_u64()?)))
        {
            let most = genres.entry(name).or_default();
            *most = (*most).max(count);
        }
        let genres = genres.into_iter().collect();
        About {
            disambiguation: text(&v["disambiguation"]),
            country: artist
                .then(|| v["country"].as_str())
                .flatten()
                .filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_uppercase()))
                .map(str::to_owned),
            area: artist.then(|| text(&v["area"]["name"])).flatten(),
            genres,
            begin: artist.then(|| date(&v["life-span"]["begin"])).flatten(),
            end: artist.then(|| date(&v["life-span"]["end"])).flatten(),
            release_type: (kind == MbKind::ReleaseGroup)
                .then(|| text(&v["primary-type"]))
                .flatten(),
            first_release_date: matches!(kind, MbKind::ReleaseGroup | MbKind::Recording)
                .then(|| date(&v["first-release-date"]))
                .flatten(),
            rating: (kind != MbKind::Release)
                .then(|| rating(&v["rating"]))
                .flatten(),
            cover_art_front: kind == MbKind::Release
                && v["cover-art-archive"]["front"] == true
                && v["cover-art-archive"]["darkened"] != true,
        }
    }
    /// What a URL is linked to: each current target with its level.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct UrlTargets {
        pub targets: Vec<(MbKind, String)>,
    }

    fn relations(v: &Value) -> Vec<UrlRelation> {
        v["relations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["target-type"] == "url" && r["ended"] != true)
            .filter_map(|r| {
                Some(UrlRelation {
                    kind: r["type"].as_str()?.to_owned(),
                    url: r["url"]["resource"].as_str()?.to_owned(),
                })
            })
            .collect()
    }
    /// `GET /url?resource=…&inc=…-rels`: the entities a URL is related to.
    pub fn parse_url(v: &Value) -> UrlTargets {
        let mut targets: Vec<(MbKind, String)> = v["relations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["ended"] != true)
            .filter_map(|r| {
                // The target sits under its type's name (`recording`, `release_group`, …).
                let name = r["target-type"].as_str()?;
                Some((MbKind::parse(name)?, mbid(r[name]["id"].as_str()?)?))
            })
            .collect();
        targets.sort();
        targets.dedup();
        UrlTargets { targets }
    }
    /// An artist credit: each name and its join phrase, in order.
    fn credit(v: &Value) -> Option<String> {
        let credit: String = v["artist-credit"]
            .as_array()?
            .iter()
            .map(|c| {
                format!(
                    "{}{}",
                    c["name"].as_str().unwrap_or_default(),
                    c["joinphrase"].as_str().unwrap_or_default()
                )
            })
            .collect();
        let credit = credit.trim();
        (!credit.is_empty()).then(|| credit.to_owned())
    }
    /// The MBIDs of the artists an entity's credit names, each once, in the credit's order.
    fn artist_ids(v: &Value) -> Vec<String> {
        let mut ids: Vec<String> = v["artist-credit"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| mbid(c["artist"]["id"].as_str()?))
            .collect();
        let mut seen = std::collections::HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        ids
    }
    /// `GET /{kind}/{mbid}?inc=url-rels…`.
    pub fn parse_entity(kind: MbKind, v: &Value) -> Option<Entity> {
        let mut isrcs: Vec<String> = v["isrcs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| s.len() == 12 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map(str::to_ascii_uppercase)
            .collect();
        isrcs.sort();
        isrcs.dedup();
        Some(Entity {
            kind,
            mbid: mbid(v["id"].as_str()?)?,
            title: v["title"]
                .as_str()
                .or_else(|| v["name"].as_str())
                .map(str::to_owned),
            urls: relations(v),
            isrcs,
            barcode: v["barcode"]
                .as_str()
                .filter(|b| (8..=14).contains(&b.len()) && b.bytes().all(|c| c.is_ascii_digit()))
                .map(str::to_owned),
            release_group: v["release-group"]["id"].as_str().and_then(mbid),
            artist: credit(v),
            artist_ids: artist_ids(v),
            disambiguation: v["disambiguation"]
                .as_str()
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(str::to_owned),
            video: v["video"].as_bool().unwrap_or(false),
            length_ms: v["length"]
                .as_u64()
                .filter(|ms| (1..=86_400_000).contains(ms)),
            artist_type: (kind == MbKind::Artist)
                .then(|| v["type"].as_str())
                .flatten()
                .filter(|t| t.len() <= 32 && t.bytes().all(|b| b.is_ascii_alphabetic()))
                .map(str::to_owned),
            about: about(kind, v),
        })
    }
    /// What an entity read asks for besides the entity: its URL relations and genres, a
    /// recording's ISRCs, a release's release group and the artist credit, and the rating of
    /// the levels MusicBrainz rates (recordings, release groups, artists; a release has no
    /// rating of its own).
    fn inc(kind: MbKind) -> &'static str {
        match kind {
            MbKind::Recording => "url-rels+isrcs+artist-credits+genres+ratings",
            MbKind::Release => "url-rels+release-groups+artist-credits+genres",
            MbKind::ReleaseGroup => "url-rels+artist-credits+genres+ratings",
            MbKind::Artist => "url-rels+genres+ratings",
        }
    }
    /// The Wikidata item an entity's own URL relations name ([`own_item`]).
    #[derive(Clone, Debug, PartialEq)]
    pub enum OwnItem {
        /// Exactly one item.
        Item(String),
        /// No `wikidata` relation.
        None,
        /// `wikidata` relations that name several items, or none that is an item.
        Unclear,
    }
    /// The item `urls`' current `wikidata` relations name, by its exact Q-id
    /// (`links::wikidata::item_link`); a relation that names no item (a property, a lexeme, a
    /// malformed link) names nothing, and when no relation names an item the answer is
    /// [`OwnItem::Unclear`].
    pub fn own_item(urls: &[UrlRelation]) -> OwnItem {
        let relations: Vec<&UrlRelation> = urls.iter().filter(|r| r.kind == "wikidata").collect();
        let mut items: Vec<String> = relations
            .iter()
            .filter_map(|r| crate::links::wikidata::item_link(&r.url).map(|(qid, _)| qid))
            .collect();
        items.sort();
        items.dedup();
        match items.as_slice() {
            [one] => OwnItem::Item(one.clone()),
            _ if relations.is_empty() => OwnItem::None,
            _ => OwnItem::Unclear,
        }
    }
    /// The URL lookup for `link` at the web service `base` (exact; MusicBrainz stores URLs as
    /// given, so the link is sent as the card has it).
    pub fn url_lookup(base: &str, link: &str) -> String {
        let mut url = url::Url::parse(&format!("{base}/url")).expect("a checked base URL");
        url.query_pairs_mut()
            .append_pair("resource", link)
            .append_pair(
                "inc",
                "recording-rels+release-rels+release-group-rels+artist-rels",
            )
            .append_pair("fmt", "json");
        url.into()
    }
    pub fn entity_lookup(base: &str, kind: MbKind, mbid: &str) -> String {
        format!("{base}/{}/{mbid}?inc={}&fmt=json", kind.as_str(), inc(kind))
    }
    /// The batched URL lookup: what each of `links` is linked to, in one request.
    pub fn urls_lookup(base: &str, links: &[String]) -> String {
        let mut url = url::Url::parse(&format!("{base}/url")).expect("a checked base URL");
        {
            let mut query = url.query_pairs_mut();
            for link in links {
                query.append_pair("resource", link);
            }
            query
                .append_pair(
                    "inc",
                    "recording-rels+release-rels+release-group-rels+artist-rels",
                )
                .append_pair("fmt", "json");
        }
        url.into()
    }
    /// At most this many links per batched URL lookup (MusicBrainz takes 100; the request line
    /// stays short).
    pub const URL_BATCH: usize = 50;
    /// Ask MusicBrainz about many links at once and cache each link's answer as its own lookup's
    /// (`url` then asks nothing). An answer applies only to the URL MusicBrainz echoes, byte for
    /// byte; a link left out is unknown (its 404 cached) only when the answer is whole
    /// (`url-count` answers) and every echo matched a link asked. A link a hub may store under
    /// several spellings (an Apple Music link's storefronts, `music::hub_spellings`) is asked
    /// under each. Best effort: a failed batch caches nothing, and its links ask alone; a busy
    /// MusicBrainz stops the batches.
    pub async fn prefetch_urls(egress: &Egress, base: &str, links: &[String]) -> Result<usize> {
        let mut seeded = 0;
        let spellings: Vec<String> = links
            .iter()
            .flat_map(|l| crate::music::hub_spellings(l))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for chunk in spellings.chunks(URL_BATCH) {
            let v = match get(egress, &urls_lookup(base, chunk), "musicbrainz").await {
                Ok(Some(v)) => v,
                Ok(None) => continue,
                Err(e) if e.downcast_ref::<RetryLater>().is_some() => return Err(e),
                Err(_) => continue,
            };
            seeded += read_batch(egress, base, chunk, &v).await?.1;
        }
        Ok(seeded)
    }
    /// What each of `links` (at most [`URL_BATCH`]) is linked to, in as few requests as their
    /// spellings allow (`music::hub_spellings`, at most [`URL_BATCH`] a request) and nothing
    /// more: `None` for a link MusicBrainz doesn't know or leaves out of its answer, the union of
    /// its spellings' targets otherwise. An error is a request's (a busy MusicBrainz's among
    /// them); no link asks again alone. Answers are cached as each spelling's own lookup's, as
    /// [`prefetch_urls`] does.
    pub async fn urls(
        egress: &Egress,
        base: &str,
        links: &[String],
    ) -> Result<Vec<Option<UrlTargets>>> {
        anyhow::ensure!(
            links.len() <= URL_BATCH,
            "at most {URL_BATCH} links a request"
        );
        // Each spelling with the link it spells, in request-sized runs.
        let asked: Vec<(usize, String)> = links
            .iter()
            .enumerate()
            .flat_map(|(n, l)| {
                crate::music::hub_spellings(l)
                    .into_iter()
                    .map(move |s| (n, s))
            })
            .collect();
        let mut out: Vec<Option<UrlTargets>> = links.iter().map(|_| None).collect();
        for chunk in asked.chunks(URL_BATCH) {
            let spellings: Vec<String> = chunk.iter().map(|(_, s)| s.clone()).collect();
            let Some(v) = get(egress, &urls_lookup(base, &spellings), "musicbrainz").await? else {
                continue;
            };
            let (answers, _) = read_batch(egress, base, &spellings, &v).await?;
            for ((n, _), answer) in chunk.iter().zip(answers) {
                if let Some(found) = answer.map(parse_url) {
                    out[*n] = Some(merged(out[*n].take(), found));
                }
            }
        }
        Ok(out)
    }
    /// Two answers for spellings of one link: every target, each once.
    fn merged(a: Option<UrlTargets>, b: UrlTargets) -> UrlTargets {
        let mut targets = a.map(|a| a.targets).unwrap_or_default();
        targets.extend(b.targets);
        targets.sort();
        targets.dedup();
        UrlTargets { targets }
    }
    /// A batch answer `v` to `chunk`: each link's answer (`None` when left out), and how many
    /// links it caches as their own lookup's: an echoed answer, and a link left out when the
    /// answer is whole and exact (MusicBrainz doesn't know it).
    async fn read_batch<'v>(
        egress: &Egress,
        base: &str,
        chunk: &[String],
        v: &'v Value,
    ) -> Result<(Vec<Option<&'v Value>>, usize)> {
        // One link is the single lookup ([`url_lookup`] builds the same request), and MusicBrainz
        // answers it in that lookup's shape, without a `urls` list: the answer is the link's,
        // and the request cached it as the link's own lookup.
        if let ([_], None) = (chunk, v["urls"].as_array()) {
            return Ok((vec![Some(v)], 1));
        }
        let answers: Vec<&Value> = v["urls"].as_array().into_iter().flatten().collect();
        let whole = v["url-count"].as_u64() == Some(answers.len() as u64);
        let exact = whole
            && answers.iter().all(|a| {
                a["resource"]
                    .as_str()
                    .is_some_and(|r| chunk.iter().any(|l| l == r))
            });
        let mut out = vec![];
        let mut seeded = 0;
        for link in chunk {
            let answer = answers
                .iter()
                .find(|a| a["resource"].as_str() == Some(link.as_str()))
                .copied();
            out.push(answer);
            if answer.is_none() && !exact {
                continue;
            }
            seed(egress, &url_lookup(base, link), "musicbrainz", answer).await?;
            seeded += 1;
        }
        Ok((out, seeded))
    }
    /// What `link` is linked to; `None` when MusicBrainz does not know the URL. A link a hub may
    /// store under several spellings (an Apple Music link's storefronts) is asked under each, in
    /// one request, and takes every spelling's targets. `base` is the web service ([`BASE`] or a
    /// mirror).
    pub async fn url(egress: &Egress, base: &str, link: &str) -> Result<Option<UrlTargets>> {
        let spellings = crate::music::hub_spellings(link);
        if let [one] = spellings.as_slice() {
            return Ok(get(egress, &url_lookup(base, one), "musicbrainz")
                .await?
                .map(|v| parse_url(&v)));
        }
        Ok(urls(egress, base, std::slice::from_ref(&link.to_owned()))
            .await?
            .pop()
            .flatten())
    }
    /// The recording relations of a recording (`inc=recording-rels`): what [`song_of_video`]
    /// reads.
    pub fn recording_rels_lookup(base: &str, mbid: &str) -> String {
        format!("{base}/recording/{mbid}?inc=recording-rels&fmt=json")
    }
    /// The song a video recording is the music video of: the one recording that is no video and
    /// names it as its current `music video` relation. MusicBrainz states it as an editor's
    /// relation between the two recordings (no title or length is compared). `None` for a
    /// recording that is no video, and for one that is the music video of none or of several
    /// (a video of two songs).
    pub async fn song_of_video(egress: &Egress, base: &str, video: &str) -> Result<Option<String>> {
        let Some(video) = mbid(video) else {
            return Ok(None);
        };
        Ok(
            get(egress, &recording_rels_lookup(base, &video), "musicbrainz")
                .await?
                .and_then(|v| parse_song_of_video(&v)),
        )
    }
    pub fn parse_song_of_video(v: &Value) -> Option<String> {
        if v["video"].as_bool() != Some(true) {
            return None;
        }
        let own = mbid(v["id"].as_str()?)?;
        let mut songs: Vec<String> = v["relations"]
            .as_array()?
            .iter()
            .filter(|r| {
                r["type"] == "music video"
                    && r["direction"] == "backward"
                    && r["target-type"] == "recording"
                    && r["ended"].as_bool() != Some(true)
                    && r["recording"]["video"].as_bool() != Some(true)
            })
            .filter_map(|r| r["recording"]["id"].as_str().and_then(mbid))
            .filter(|id| *id != own)
            .collect();
        songs.sort();
        songs.dedup();
        match songs.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        }
    }
    /// A recording's original album: of its official albums, the earliest release of a release
    /// group that is an Album with no secondary type (not a compilation, live or remix album);
    /// the release group's title.
    pub async fn original_album(
        egress: &Egress,
        base: &str,
        recording: &str,
    ) -> Result<Option<String>> {
        let Some(recording) = mbid(recording) else {
            return Ok(None);
        };
        let url = format!("{base}/release?recording={recording}&type=album&status=official&inc=release-groups&limit=100&fmt=json");
        Ok(get(egress, &url, "musicbrainz")
            .await?
            .and_then(|v| parse_original_album(&v)))
    }
    pub fn parse_original_album(v: &Value) -> Option<String> {
        v["releases"]
            .as_array()?
            .iter()
            .filter(|r| {
                let group = &r["release-group"];
                group["primary-type"] == "Album"
                    && group["secondary-types"]
                        .as_array()
                        .is_none_or(Vec::is_empty)
            })
            .filter_map(|r| {
                let date = r["date"].as_str().filter(|d| d.len() >= 4)?;
                let title = r["release-group"]["title"].as_str()?.trim();
                (!title.is_empty()).then_some((date, title))
            })
            .min()
            .map(|(_, title)| title.to_owned())
    }
    /// One deliberately bounded release page for recording containment/artwork. A cap is not
    /// a transient failure; true HTTP/shape failures still retry and preserve prior evidence.
    pub async fn recording_releases(
        egress: &Egress,
        base: &str,
        recording: &str,
    ) -> Result<Vec<Value>> {
        let url = format!("{base}/release?recording={recording}&status=official&inc=release-groups+media+url-rels&limit=100&fmt=json");
        let Some(v) = get(egress, &url, "musicbrainz").await? else {
            return Ok(Vec::new());
        };
        let Some(rows) = v.get("releases").and_then(Value::as_array) else {
            return Err(RetryLater {
                class: "musicbrainz_release_shape",
                seconds: 60,
            }
            .into());
        };
        let Some(count) = v.get("release-count").and_then(Value::as_u64) else {
            return Err(RetryLater {
                class: "musicbrainz_release_shape",
                seconds: 60,
            }
            .into());
        };
        if count > rows.len() as u64 || rows.len() > 100 {
            tracing::debug!(recording, count, "recording release page bounded");
        }
        Ok(rows.iter().take(100).cloned().collect())
    }

    /// The official releases MusicBrainz lists for `query` (`recording={mbid}&type=album`,
    /// `release-group={mbid}`), each with its release group, media and URL relations: up to
    /// `pages` pages of 100, in MusicBrainz's order (not by date); and whether that is every one
    /// (as many as its `release-count` says). A page it doesn't answer, or the page cap, leaves
    /// the list incomplete.
    pub async fn releases(
        egress: &Egress,
        base: &str,
        query: &str,
        pages: usize,
    ) -> Result<(Vec<Value>, bool)> {
        let mut releases = vec![];
        let mut count = None;
        for page in 0..pages {
            let offset = if page == 0 {
                String::new()
            } else {
                format!("&offset={}", page * 100)
            };
            let url = format!(
                "{base}/release?{query}&status=official&inc=release-groups+media+url-rels&limit=100{offset}&fmt=json"
            );
            let Some(v) = get(egress, &url, "musicbrainz").await? else {
                return Ok((releases, false));
            };
            let batch = v["releases"].as_array().cloned().unwrap_or_default();
            count = v["release-count"].as_u64().map(|c| c as usize);
            let empty = batch.is_empty();
            releases.extend(batch);
            if empty || count.is_some_and(|c| releases.len() >= c) {
                break;
            }
        }
        let complete = count.is_some_and(|c| releases.len() >= c);
        Ok((releases, complete))
    }
    /// A recording an ISRC is on, with its length when MusicBrainz states one.
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub struct IsrcRecording {
        pub mbid: String,
        pub length_ms: Option<u64>,
    }
    /// The recordings an ISRC is on; `None` when MusicBrainz does not know the ISRC.
    pub async fn isrc(
        egress: &Egress,
        base: &str,
        isrc: &str,
    ) -> Result<Option<Vec<IsrcRecording>>> {
        let Some(isrc) = crate::music::isrc(isrc) else {
            return Ok(None);
        };
        Ok(get(
            egress,
            &format!("{base}/isrc/{isrc}?fmt=json"),
            "musicbrainz",
        )
        .await?
        .map(|v| parse_isrc(&v)))
    }
    /// `GET /release?query=barcode:…`: the releases carrying exactly `upc` (a GTIN-13; a
    /// 12-digit UPC-A is asked for in both spellings, as MusicBrainz stores barcodes as given),
    /// each once; empty when MusicBrainz has none. The search matches the barcode field alone,
    /// and the answer is checked against it.
    pub async fn barcode(egress: &Egress, base: &str, upc: &str) -> Result<Vec<String>> {
        let Some(upc) = crate::barcode::gtin13(upc) else {
            return Ok(vec![]);
        };
        Ok(get(egress, &barcode_lookup(base, &upc), "musicbrainz")
            .await?
            .map(|v| parse_barcode(&v, &upc))
            .unwrap_or_default())
    }
    pub fn barcode_lookup(base: &str, upc: &str) -> String {
        let query = match upc.strip_prefix('0').filter(|_| upc.len() == 13) {
            Some(short) => format!("barcode:({upc} OR {short})"),
            None => format!("barcode:{upc}"),
        };
        let mut url = url::Url::parse(&format!("{base}/release")).expect("a checked base URL");
        url.query_pairs_mut()
            .append_pair("query", &query)
            .append_pair("fmt", "json")
            .append_pair("limit", "10");
        url.into()
    }
    /// The releases of a barcode search whose barcode is `upc` once normalised, each once.
    pub fn parse_barcode(v: &Value, upc: &str) -> Vec<String> {
        let mut ids: Vec<String> = v["releases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| {
                r["barcode"]
                    .as_str()
                    .and_then(crate::barcode::gtin13)
                    .is_some_and(|b| b == upc)
            })
            .filter_map(|r| mbid(r["id"].as_str()?))
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }
    /// `GET /isrc/{ISRC}`: the recordings, each once, by MBID.
    pub fn parse_isrc(v: &Value) -> Vec<IsrcRecording> {
        let mut recordings: Vec<IsrcRecording> = v["recordings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| {
                Some(IsrcRecording {
                    mbid: mbid(r["id"].as_str()?)?,
                    length_ms: r["length"]
                        .as_u64()
                        .filter(|ms| (1..=86_400_000).contains(ms)),
                })
            })
            .collect();
        recordings.sort();
        recordings.dedup_by(|a, b| a.mbid == b.mbid);
        recordings
    }
    /// A work a recording is a performance of, with the work's own URL relations.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Work {
        pub mbid: String,
        pub urls: Vec<UrlRelation>,
    }
    /// A recording with the works it performs and their URL relations, in one read.
    pub fn works_lookup(base: &str, recording: &str) -> String {
        format!("{base}/recording/{recording}?inc=work-rels+work-level-rels+url-rels&fmt=json")
    }
    /// The works a `works_lookup` answer's recording is a current performance of, each once.
    pub fn parse_works(v: &Value) -> Vec<Work> {
        let mut works: Vec<Work> = v["relations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| {
                r["target-type"] == "work" && r["type"] == "performance" && r["ended"] != true
            })
            .filter_map(|r| {
                Some(Work {
                    mbid: mbid(r["work"]["id"].as_str()?)?,
                    urls: relations(&r["work"]),
                })
            })
            .collect();
        works.sort_by(|a, b| a.mbid.cmp(&b.mbid));
        works.dedup_by(|a, b| a.mbid == b.mbid);
        works
    }
    /// The works a recording performs; none when the MBID is unknown.
    pub async fn works(egress: &Egress, base: &str, recording: &str) -> Result<Vec<Work>> {
        let Some(id) = mbid(recording) else {
            return Ok(vec![]);
        };
        Ok(get(egress, &works_lookup(base, &id), "musicbrainz")
            .await?
            .map(|v| parse_works(&v))
            .unwrap_or_default())
    }
    /// One entity with its URL relations; `None` when the MBID is unknown.
    pub async fn entity(
        egress: &Egress,
        base: &str,
        kind: MbKind,
        id: &str,
    ) -> Result<Option<Entity>> {
        let Some(id) = mbid(id) else {
            return Ok(None);
        };
        Ok(get(egress, &entity_lookup(base, kind, &id), "musicbrainz")
            .await?
            .and_then(|v| parse_entity(kind, &v)))
    }
}

pub mod cover_art {
    //! The Cover Art Archive (MusicBrainz's): the front cover of a release or a release group,
    //! by its MBID.
    //!
    //! One request a cover: `GET /{release|release-group}/{mbid}/front-500` with the redirect
    //! kept, not followed. The archive answers a cover it holds with a redirect to the file on
    //! archive.org, whose name carries the MBID of the release the cover is of
    //! (`https://archive.org/download/mbid-{release}/mbid-{release}-{image id}_thumb500.jpg`),
    //! and a release or release group without one with 404. A release group's cover is one of
    //! its releases', which the archive chooses. The image a card stores is that release's
    //! `front-500` thumbnail on the archive's own host (its documented address, served over
    //! https), so the image and its credit name the same release; nothing is downloaded.
    use super::*;

    /// The archive's API.
    pub const BASE: &str = "https://coverartarchive.org";
    /// The address of the `kind` entity `mbid`'s front cover, 500 pixels wide: a release's or a
    /// release group's (`None` for another kind, or an MBID that is not one).
    pub fn front_500(kind: MbKind, mbid: &str) -> Option<String> {
        let mbid = super::mbid(mbid)?;
        matches!(kind, MbKind::Release | MbKind::ReleaseGroup)
            .then(|| format!("{BASE}/{}/{mbid}/front-500", kind.as_str()))
    }
    /// A front cover the archive holds.
    #[derive(Clone, Debug, PartialEq)]
    pub struct Front {
        /// The 500-pixel thumbnail of the release's front cover ([`front_500`]).
        pub image: String,
        /// The release the cover is of (for a release, itself).
        pub release: String,
    }
    /// The release a redirect to a front cover's 500-pixel thumbnail names, written exactly as
    /// `https://archive.org/download/mbid-{release}/mbid-{release}-{image id}_thumb500.jpg`
    /// (the same canonical MBID twice, an image ID of digits); `None` for any other address.
    pub fn redirect_release(location: &str) -> Option<String> {
        let url = url::Url::parse(location).ok()?;
        if url.scheme() != "https"
            || url.host_str() != Some("archive.org")
            || url.port().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let segments: Vec<&str> = url.path_segments()?.collect();
        let ["download", item, file] = segments.as_slice() else {
            return None;
        };
        let release = super::mbid(item.strip_prefix("mbid-")?)?;
        // The item's own name: canonical MBIDs only (an upper-case one is another spelling).
        if *item != format!("mbid-{release}") {
            return None;
        }
        let image_id = file
            .strip_prefix(&format!("{item}-"))?
            .strip_suffix("_thumb500.jpg")?;
        ((1..=20).contains(&image_id.len()) && image_id.bytes().all(|b| b.is_ascii_digit()))
            .then_some(release)
    }
    /// The archive's answer to a `front_500` request for the `kind` entity `mbid`: a redirect to
    /// a file of a release ([`redirect_release`]) is its front cover; for a release, a file of
    /// that release only. 404 (and 410) is none. 429 and 5xx are a retry; any other answer (a
    /// redirect to another address, another status) proves nothing and is an error, so the
    /// caller keeps what it had.
    pub fn read_front(kind: MbKind, mbid: &str, fetched: &Fetched) -> Result<Option<Front>> {
        crate::resolver::busy(fetched, "cover_art_busy")?;
        match fetched.status {
            301 | 302 | 303 | 307 | 308 => {}
            404 | 410 => return Ok(None),
            status => bail!("the Cover Art Archive answered {status}"),
        }
        let Some(release) = fetched.location.as_deref().and_then(redirect_release) else {
            bail!("the Cover Art Archive redirected to an address that names no release's cover");
        };
        if kind == MbKind::Release && super::mbid(mbid).as_deref() != Some(release.as_str()) {
            bail!("the Cover Art Archive redirected to another release's cover");
        }
        match front_500(MbKind::Release, &release) {
            Some(image) => Ok(Some(Front { image, release })),
            None => bail!("no cover address for release {release}"),
        }
    }
    fn options() -> FetchOptions {
        FetchOptions {
            accept: Some("image/*".into()),
            keep_redirect: true,
            ..Default::default()
        }
    }
    /// The front cover of release or release group `mbid` ([`read_front`]), in one request; an
    /// answer is kept for `limits.discovery_cache_secs`. `None` for another kind of entity,
    /// without a request.
    pub async fn front(egress: &Egress, kind: MbKind, mbid: &str) -> Result<Option<Front>> {
        let Some(url) = front_500(kind, mbid) else {
            return Ok(None);
        };
        let fetched = egress
            .discover(&url, &options(), egress.config().discovery_secs)
            .await?;
        let front = read_front(kind, mbid, &fetched);
        if front
            .as_ref()
            .err()
            .is_some_and(|e| e.downcast_ref::<RetryLater>().is_some())
        {
            egress.shorten_discovery(&url, &options(), 1).await?;
        }
        front
    }
}

pub mod wikidata {
    //! Wikidata: an item's best-rank external IDs and its Wikipedia (and other) sitelinks, and
    //! the item that carries one external ID.
    use super::*;

    pub const API: &str = "https://www.wikidata.org/w/api.php";

    /// An item as a source needs it.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Item {
        pub qid: String,
        /// External-ID and string claims at their best rank (preferred if any, else normal;
        /// deprecated never), by property.
        pub ids: BTreeMap<String, Vec<String>>,
        /// Sitelinks: site (`enwiki`, `dewiki`, `commonswiki`, …) → page URL.
        pub sitelinks: BTreeMap<String, String>,
        /// The items this one says replaced it (P1366, "replaced by") and that it replaces
        /// (P1365), at their best rank: a discontinued product and its successor.
        pub replaced_by: Vec<String>,
        pub replaces: Vec<String>,
        /// The works this one is an edition or translation of (P629), at their best rank.
        pub edition_of: Vec<String>,
        /// The classes it is an instance of (P31), at their best rank: a disambiguation page's
        /// item is one of Q4167410.
        pub instance_of: Vec<String>,
        /// Its official websites (P856), at their best rank, as written.
        pub websites: Vec<String>,
    }
    impl Item {
        pub fn id(&self, property: &str) -> &[String] {
            self.ids.get(property).map_or(&[], Vec::as_slice)
        }
        /// Its one official website ([`single`]): an `http` or `https` link with a host, as a URL
        /// spells it. Two best-rank websites are a tie and give none.
        pub fn website(&self) -> Option<String> {
            let web = |v: &String| {
                url::Url::parse(v)
                    .ok()
                    .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
                    .map(|u| u.to_string())
            };
            single(self.websites.iter().filter_map(web), |_| true)
        }
    }
    /// The item found by an exact external ID.
    #[derive(Clone, Debug, PartialEq)]
    pub enum Found {
        None,
        One(Box<Item>),
        /// Several items carry the ID at their best rank: no item is chosen.
        Ambiguous(usize),
    }

    /// The value snaks of one property's statements (`claims`, its list) at their best rank, as
    /// Wikidata's own "truthy" reading has them: the preferred statements when any is, else the
    /// normal ones; never a deprecated one. A statement without a rank counts as normal. Of
    /// those, the main snaks that hold a value (`snaktype` `value`, the default; no `somevalue`
    /// or `novalue`), in order. Every reader of Wikidata statements takes them from here.
    pub fn best(claims: &Value) -> Vec<&Value> {
        let claims = claims.as_array().map_or(&[][..], Vec::as_slice);
        let preferred = claims.iter().any(|c| c["rank"] == "preferred");
        claims
            .iter()
            .filter(|c| match c["rank"].as_str().unwrap_or("normal") {
                "preferred" => true,
                "normal" => !preferred,
                _ => false,
            })
            .map(|c| &c["mainsnak"])
            .filter(|s| s["snaktype"].as_str().unwrap_or("value") == "value")
            .collect()
    }
    /// A property's datatype (`external-id`, `url`, …), from its statements (`claims`, its list):
    /// it is the same in each of them, whatever their rank.
    pub fn datatype(claims: &Value) -> Option<&str> {
        claims
            .as_array()?
            .iter()
            .find_map(|c| c["mainsnak"]["datatype"].as_str())
    }
    /// The one value of a property that identifies or links (an external ID, an official
    /// website), from its best-rank values ([`best`]): of the `valid` ones, each distinct value
    /// counted once, there must be exactly one. Two valid values are a tie, which nothing breaks,
    /// so they give nothing (a wrong link would join or link the wrong cards); an invalid one
    /// (another format's spelling of the same ID, kept beside the current one) is left out first.
    /// A value only shown or typed by takes [`first`].
    pub fn single<T: PartialEq>(
        values: impl IntoIterator<Item = T>,
        valid: impl Fn(&T) -> bool,
    ) -> Option<T> {
        let mut one: Option<T> = None;
        for value in values.into_iter().filter(|v| valid(v)) {
            match &one {
                Some(seen) if *seen == value => {}
                Some(_) => return None,
                None => one = Some(value),
            }
        }
        one
    }

    /// The value a claim shows or types a card by (an image, a place, a date): the first of its
    /// best-rank values ([`best`]) that `read` reads, in statement order. A tie keeps its first
    /// value: a picture or a date shown is a choice no card joins by. Identifiers and links take
    /// [`single`] instead, as a wrong one would join or link the wrong thing.
    pub fn first<T, U>(
        values: impl IntoIterator<Item = T>,
        read: impl FnMut(T) -> Option<U>,
    ) -> Option<U> {
        values.into_iter().find_map(read)
    }

    /// `wbgetentities` with `props=claims|sitelinks/urls`.
    pub fn parse_entities(v: &Value) -> Vec<Item> {
        let mut items: Vec<Item> = v["entities"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, e)| {
                if e.get("missing").is_some() || e["type"] != "item" {
                    return None;
                }
                let qid = qid(e["id"].as_str().unwrap_or(id))?;
                let mut ids = BTreeMap::new();
                for (property, claims) in e["claims"].as_object().into_iter().flatten() {
                    let values: Vec<String> = best(claims)
                        .into_iter()
                        .filter(|s| {
                            matches!(s["datatype"].as_str(), Some("external-id" | "string"))
                        })
                        .filter_map(|s| s["datavalue"]["value"].as_str())
                        .map(str::to_owned)
                        .collect();
                    if !values.is_empty() {
                        ids.insert(property.clone(), values);
                    }
                }
                let sitelinks = e["sitelinks"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(site, l)| Some((site.clone(), l["url"].as_str()?.to_owned())))
                    .collect();
                Some(Item {
                    qid,
                    ids,
                    sitelinks,
                    replaced_by: item_values(&e["claims"]["P1366"]),
                    edition_of: item_values(&e["claims"]["P629"]),
                    replaces: item_values(&e["claims"]["P1365"]),
                    instance_of: item_values(&e["claims"]["P31"]),
                    websites: best(&e["claims"]["P856"])
                        .into_iter()
                        .filter_map(|s| s["datavalue"]["value"].as_str())
                        .map(str::to_owned)
                        .collect(),
                })
            })
            .collect();
        items.sort_by(|a, b| a.qid.cmp(&b.qid));
        items
    }
    /// The items an item-valued property names, at its best rank (preferred if any, else
    /// normal; deprecated never).
    fn item_values(claims: &Value) -> Vec<String> {
        best(claims)
            .into_iter()
            .filter_map(|s| qid(s["datavalue"]["value"]["id"].as_str()?))
            .collect()
    }
    /// `list=search` hits as item IDs.
    pub fn parse_search(v: &Value) -> Vec<String> {
        v["query"]["search"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| qid(h["title"].as_str()?))
            .collect()
    }
    /// At most this many items per batched read (Wikidata takes 50; an item can be megabytes).
    pub const ITEM_BATCH: usize = 10;
    /// Read many items at once and cache each one as its own read's answer (`items` with one
    /// Q-id then asks nothing). Best effort: a batch past the body cap caches nothing.
    pub async fn prefetch_items(egress: &Egress, qids: &[String]) -> Result<usize> {
        let mut seeded = 0;
        for chunk in qids.chunks(ITEM_BATCH) {
            let Ok(Some(v)) = get(egress, &entities_lookup(chunk), "wikidata").await else {
                continue;
            };
            for qid in chunk {
                if let Some(entity) = v["entities"].get(qid) {
                    let one = serde_json::json!({"entities": {qid.as_str(): entity}});
                    seed(
                        egress,
                        &entities_lookup(std::slice::from_ref(qid)),
                        "wikidata",
                        Some(&one),
                    )
                    .await?;
                    seeded += 1;
                }
            }
        }
        Ok(seeded)
    }
    pub fn entities_lookup(qids: &[String]) -> String {
        format!(
            "{API}?action=wbgetentities&ids={}&props=claims%7Csitelinks%2Furls&format=json",
            qids.join("%7C")
        )
    }
    /// A property ID (`P` and digits) and an external-ID value the search syntax can carry
    /// exactly (letters, digits and `._:-/`, at most 200 bytes; a Trakt ID is `shows/breaking-bad`).
    fn statement(property: &str, value: &str) -> Option<String> {
        let digits = property.strip_prefix('P')?;
        let property_ok = (1..=8).contains(&digits.len())
            && !digits.starts_with('0')
            && digits.bytes().all(|b| b.is_ascii_digit());
        let value_ok = (1..=200).contains(&value.len())
            && value.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-' | b'/')
            });
        (property_ok && value_ok).then(|| format!("haswbstatement:{property}={value}"))
    }
    /// The most items one `haswbstatement` search returns (and `item_with` reads back).
    pub const SEARCH_LIMIT: usize = 5;
    #[cfg(any(test, feature = "test-util"))]
    pub fn search_lookup(property: &str, value: &str) -> Option<String> {
        search_lookup_any(&[(property, value)])
    }
    /// The most statements one search asks for at once ([`search_lookup_any`]).
    pub const SEARCH_ANY_MAX: usize = 64;
    /// One search for items carrying any of `statements` (property and value), in the search's
    /// own alternatives (`haswbstatement:P212=a|P957=b`); one statement is `search_lookup`'s.
    /// `None` when there are none, more than [`SEARCH_ANY_MAX`], or one the syntax can't carry.
    pub fn search_lookup_any(statements: &[(&str, &str)]) -> Option<String> {
        if statements.is_empty() || statements.len() > SEARCH_ANY_MAX {
            return None;
        }
        let parts = statements
            .iter()
            .map(|(p, v)| {
                statement(p, v).map(|s| s.trim_start_matches("haswbstatement:").to_owned())
            })
            .collect::<Option<Vec<String>>>()?;
        let query = format!("haswbstatement:{}", parts.join("|"));
        let mut url = url::Url::parse(API).expect("constant URL");
        url.query_pairs_mut()
            .append_pair("action", "query")
            .append_pair("list", "search")
            .append_pair("srsearch", &query)
            .append_pair("srlimit", &SEARCH_LIMIT.to_string())
            .append_pair("format", "json");
        Some(url.into())
    }
    /// One search for the items carrying any of `values` for `property`
    /// (`haswbstatement:P1=a|P1=b`): a value written several ways (a repository's address with
    /// and without `.git`) asks once. `None` when a value is no exact value the search can carry.
    pub fn search_any_lookup(property: &str, values: &[String]) -> Option<String> {
        let query = values
            .iter()
            .map(|v| statement(property, v).map(|s| s["haswbstatement:".len()..].to_owned()))
            .collect::<Option<Vec<String>>>()?
            .join("|");
        if values.is_empty() {
            return None;
        }
        let mut url = url::Url::parse(API).expect("constant URL");
        url.query_pairs_mut()
            .append_pair("action", "query")
            .append_pair("list", "search")
            .append_pair("srsearch", &format!("haswbstatement:{query}"))
            .append_pair("srlimit", &SEARCH_LIMIT.to_string())
            .append_pair("format", "json");
        Some(url.into())
    }
    /// The items the search index proposes for any of `values` of `property`
    /// ([`search_any_lookup`]), at most [`SEARCH_LIMIT`]; `None` when more carry them (whichever
    /// one the caller verifies, others went unread). The index only proposes: the caller reads
    /// each item back and compares its claims.
    pub async fn search_any(
        egress: &Egress,
        property: &str,
        values: &[String],
    ) -> Result<Option<Vec<String>>> {
        let Some(lookup) = search_any_lookup(property, values) else {
            return Ok(Some(vec![]));
        };
        let answer = get(egress, &lookup, "wikidata").await?;
        let total = answer
            .as_ref()
            .and_then(|v| v["query"]["searchinfo"]["totalhits"].as_u64())
            .unwrap_or(0);
        if total > SEARCH_LIMIT as u64 {
            return Ok(None);
        }
        Ok(Some(answer.map(|v| parse_search(&v)).unwrap_or_default()))
    }
    /// The value a page's link holds for a property whose formatter is `template` (`$1` for the
    /// value): the inverse of the URL a property table builds, so a page any table links to is
    /// also a starting point (`item_with`). Host case, `www.` and the scheme never matter. In the
    /// path, the value is what lies between the template's text around `$1` (decoded; a trailing
    /// `/` is the page's); in the query, the named parameter's value, whatever else the query
    /// holds (`hl=`). The caller validates the value as the property's.
    pub fn template_value(template: &str, uri: &str) -> Option<String> {
        let (head, tail) = template.split_once("$1")?;
        let url = url::Url::parse(uri).ok()?;
        if !matches!(url.scheme(), "https" | "http")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let (_, rest) = head.split_once("://")?;
        let (host, path_head) = rest.split_once('/').unwrap_or((rest, ""));
        let bare = |h: &str| h.trim_start_matches("www.").to_ascii_lowercase();
        if bare(url.host_str()?) != bare(host) {
            return None;
        }
        let decode = |v: &str| {
            percent_encoding::percent_decode_str(v)
                .decode_utf8()
                .ok()
                .map(|v| v.into_owned())
        };
        let value = match path_head.split_once('?') {
            // `/path?name=$1`: the same path, the named parameter.
            Some((path, query)) => {
                let name = query.strip_suffix('=')?;
                if !tail.is_empty()
                    || url.path().trim_end_matches('/') != format!("/{path}").trim_end_matches('/')
                {
                    return None;
                }
                url.query_pairs()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.into_owned())?
            }
            None => {
                let rest = url.path().strip_prefix(&format!("/{path_head}"))?;
                let rest = rest.trim_end_matches('/');
                let rest = rest
                    .strip_suffix(tail.trim_end_matches('/'))
                    .unwrap_or(rest);
                decode(rest)?
            }
        };
        (!value.is_empty()).then_some(value)
    }
    /// One item's pages on every site and its English description, alone (no claims).
    pub fn pages_lookup(qid: &str) -> String {
        format!("{API}?action=wbgetentities&ids={qid}&props=sitelinks%2Furls%7Cdescriptions&languages=en&format=json")
    }
    /// The badges Wikidata gives a sitelink to a redirect ("sitelink to redirect", "intentional
    /// sitelink to redirect"): the page it names is about something else (a song's redirects to
    /// its album).
    pub const REDIRECT_BADGES: [&str; 2] = ["Q70893996", "Q70894304"];
    /// An item's pages on other sites and its English description.
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Pages {
        /// Site (`enwiki`, `dewiki`, …) → page URL; a sitelink to a redirect is left out.
        pub sitelinks: BTreeMap<String, String>,
        /// The English description, trimmed; `None` when empty.
        pub description: Option<String>,
    }
    /// A `pages_lookup` answer: the one item it holds (which may be the item an ID redirects
    /// to); `None` when it holds none, or several.
    pub fn parse_pages(v: &Value) -> Option<Pages> {
        let entities = v["entities"].as_object()?;
        let mut items = entities
            .values()
            .filter(|e| e.get("missing").is_none() && e["type"] == "item");
        let (Some(item), None) = (items.next(), items.next()) else {
            return None;
        };
        let sitelinks = item["sitelinks"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, link)| {
                !link["badges"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|b| b.as_str().is_some_and(|b| REDIRECT_BADGES.contains(&b)))
            })
            .filter_map(|(site, link)| Some((site.clone(), link["url"].as_str()?.to_owned())))
            .collect();
        let description = item["descriptions"]["en"]["value"]
            .as_str()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(str::to_owned);
        Some(Pages {
            sitelinks,
            description,
        })
    }
    /// Item `qid`'s pages and English description; `None` when the item is unknown.
    pub async fn pages(egress: &Egress, qid: &str) -> Result<Option<Pages>> {
        let Some(qid) = super::qid(qid) else {
            return Ok(None);
        };
        Ok(get(egress, &pages_lookup(&qid), "wikidata")
            .await?
            .and_then(|v| parse_pages(&v)))
    }
    /// One item's claims of one property alone.
    pub fn claims_lookup(qid: &str, property: &str) -> String {
        format!("{API}?action=wbgetclaims&entity={qid}&property={property}&format=json")
    }
    /// The Commons file names a `claims_lookup` answer holds for `property`, at its best rank
    /// (preferred if any, else normal; deprecated never), in order.
    pub fn parse_files(v: &Value, property: &str) -> Vec<String> {
        best(&v["claims"][property])
            .into_iter()
            .filter(|s| s["datatype"] == "commonsMedia")
            .filter_map(|s| s["datavalue"]["value"].as_str())
            .map(str::to_owned)
            .collect()
    }
    /// The Commons files item `qid` names for `property` (`P18`, its image).
    pub async fn files(egress: &Egress, qid: &str, property: &str) -> Result<Vec<String>> {
        let Some(qid) = super::qid(qid) else {
            return Ok(vec![]);
        };
        Ok(get(egress, &claims_lookup(&qid, property), "wikidata")
            .await?
            .map(|v| parse_files(&v, property))
            .unwrap_or_default())
    }
    /// Up to 50 items by ID; an unknown ID is left out, a redirected one answers as the item it
    /// redirects to.
    pub async fn items(egress: &Egress, qids: &[String]) -> Result<Vec<Item>> {
        let mut qids: Vec<String> = qids.iter().filter_map(|q| qid(q)).collect();
        qids.sort();
        qids.dedup();
        qids.truncate(50);
        if qids.is_empty() {
            return Ok(vec![]);
        }
        Ok(get(egress, &entities_lookup(&qids), "wikidata")
            .await?
            .map(|v| parse_entities(&v))
            .unwrap_or_default())
    }
    /// The labels of up to 50 items in English, else in no language (`mul`, the label Wikidata
    /// holds for many names in place of an English one).
    pub fn labels_lookup(qids: &[String]) -> String {
        format!(
            "{API}?action=wbgetentities&ids={}&props=labels&languages=en%7Cmul&format=json",
            qids.join("%7C")
        )
    }
    /// A `labels_lookup` answer: each item's English label, else its `mul` label, by Q-id (a
    /// redirected ID under the ID asked for, as Wikidata answers it). Empty labels are left out.
    pub fn parse_labels(v: &Value) -> BTreeMap<String, String> {
        v["entities"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, e)| {
                let label = ["en", "mul"].iter().find_map(|l| {
                    e["labels"][*l]["value"]
                        .as_str()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                })?;
                Some((qid(id)?, label.to_owned()))
            })
            .collect()
    }
    /// The labels of `qids` ([`parse_labels`]), 50 to a request; unknown items are left out.
    pub async fn labels(egress: &Egress, qids: &[String]) -> Result<BTreeMap<String, String>> {
        let mut qids: Vec<String> = qids.iter().filter_map(|q| qid(q)).collect();
        qids.sort();
        qids.dedup();
        let mut labels = BTreeMap::new();
        for chunk in qids.chunks(50) {
            if let Some(v) = get(egress, &labels_lookup(chunk), "wikidata").await? {
                labels.extend(parse_labels(&v));
            }
        }
        Ok(labels)
    }
    /// The `wbgetentities` answer for `qids` as JSON, for a reader that needs the entities as
    /// Wikidata sends them (the request [`items`] makes for the same IDs, so both share its
    /// cached answer): `None` for a 404. A busy Wikidata, one that says so with 200 too, is a
    /// retry and no answer the cache keeps.
    pub(crate) async fn entities_answer(egress: &Egress, qids: &[String]) -> Result<Option<Value>> {
        get(egress, &entities_lookup(qids), "wikidata").await
    }
    /// [`entities_answer`] for many items in one request that takes `deadline` at most, kept in no
    /// cache: such an answer is megabytes.
    pub(crate) async fn entities_once(
        egress: &Egress,
        qids: &[String],
        deadline: std::time::Duration,
    ) -> Result<Value> {
        let options = FetchOptions {
            request_deadline: Some(deadline),
            ..options(egress, "wikidata")
        };
        let fetched = egress.fetch_with(&entities_lookup(qids), &options).await?;
        match json(&fetched, "wikidata")? {
            Some(answer) => Ok(answer),
            None => bail!("wikidata answered 404"),
        }
    }
    /// The one item carrying `value` for `property` at its best rank. The search index only
    /// proposes; each hit is read back and its claim compared byte for byte, so a stale index
    /// or a deprecated claim never joins. Two or more verified items are ambiguous.
    pub async fn item_with(egress: &Egress, property: &str, value: &str) -> Result<Found> {
        item_with_any(egress, &[(property, value)]).await
    }
    /// The one item carrying any of `statements` (property and value) at its best rank, by one
    /// search ([`search_lookup_any`]), verified as [`item_with`] verifies: an exact ID written
    /// several ways (an ISBN's hyphenations) is still one search.
    pub async fn item_with_any(egress: &Egress, statements: &[(&str, &str)]) -> Result<Found> {
        let Some(lookup) = search_lookup_any(statements) else {
            return Ok(Found::None);
        };
        let answer = get(egress, &lookup, "wikidata").await?;
        // More items carry the value than the search returned: whichever one verifies, others
        // went unread, so no item is chosen.
        let total = answer
            .as_ref()
            .and_then(|v| v["query"]["searchinfo"]["totalhits"].as_u64())
            .unwrap_or(0);
        if total > SEARCH_LIMIT as u64 {
            return Ok(Found::Ambiguous(total as usize));
        }
        let hits = answer.map(|v| parse_search(&v)).unwrap_or_default();
        let read = match items(egress, &hits).await {
            // Items over the cap together: each alone. One over it alone can't be verified, so
            // the search has no answer (its refusal).
            Err(e) if hits.len() > 1 && crate::resolver::egress::over_cap(&e) => {
                let mut read = vec![];
                for qid in &hits {
                    read.extend(items(egress, std::slice::from_ref(qid)).await?);
                }
                read
            }
            read => read?,
        };
        Ok(verified_any(read, statements))
    }
    /// The verification step of [`item_with`]. Of several items carrying the ID, one that
    /// another of them replaces (its "replaced by", or the other's "replaces": TextSecure and
    /// Signal share Signal's Android package) is the past and gives way to its successor.
    #[cfg(any(test, feature = "test-util"))]
    pub fn verified(items: Vec<Item>, property: &str, value: &str) -> Found {
        verified_any(items, &[(property, value)])
    }
    /// `verified` for an item carrying any of `statements`.
    pub fn verified_any(items: Vec<Item>, statements: &[(&str, &str)]) -> Found {
        let mut matching: Vec<Item> = items
            .into_iter()
            .filter(|i| {
                statements
                    .iter()
                    .any(|(p, value)| i.id(p).iter().any(|v| v == value))
            })
            .collect();
        if matching.len() > 1 {
            let succeeded = |old: &Item| {
                matching.iter().any(|new| {
                    new.qid != old.qid
                        && (old.replaced_by.contains(&new.qid) || new.replaces.contains(&old.qid))
                })
            };
            let past: Vec<String> = matching
                .iter()
                .filter(|i| succeeded(i))
                .map(|i| i.qid.clone())
                .collect();
            matching.retain(|i| !past.contains(&i.qid));
        }
        match matching.len() {
            0 => Found::None,
            1 => Found::One(Box::new(matching.remove(0))),
            n => Found::Ambiguous(n),
        }
    }
    /// Whether `value` is the one value `item` carries for `property` at its best rank, by the
    /// rule of [`single`]: of the values `valid` accepts (and `value` itself, the ID at hand),
    /// each distinct one counted once, `value` is the only one. An item with several (a game and
    /// its expansion pass, two packages of one app, two pages of one place) is not one page's: its
    /// Q-id is no key of a page that is one of them.
    pub fn only_value(
        item: &Item,
        property: &str,
        value: &str,
        valid: impl Fn(&str) -> bool,
    ) -> bool {
        only(item.id(property), value, valid)
    }
    /// [`only_value`] for a property's best-rank `values` ([`best`]) read from a raw item.
    pub fn only<V: AsRef<str>>(
        values: impl IntoIterator<Item = V>,
        value: &str,
        valid: impl Fn(&str) -> bool,
    ) -> bool {
        let values = values.into_iter().map(|v| v.as_ref().to_owned());
        single(values, |v| v == value || valid(v)).as_deref() == Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A hub's answer is kept for `limits.discovery_cache_secs`: asked once within it, asked
    /// again after it.
    #[tokio::test(start_paused = true)]
    async fn a_hub_answer_is_kept_for_the_discovery_cache_secs() {
        let url = "https://www.wikidata.org/wiki/Special:EntityData/Q1.json";
        let (_, recorded) = crate::sources::fixture::egress(vec![(
            url,
            200,
            "application/json",
            br#"{"entities":{}}"#.to_vec(),
        )]);
        let egress = Egress::with_backends(
            crate::config::EgressConfig {
                discovery_secs: 7200,
                ..Default::default()
            },
            std::sync::Arc::new(crate::sources::fixture::PublicDns),
            recorded.clone(),
        );
        get(&egress, url, "wikidata").await.unwrap().unwrap();
        tokio::time::advance(std::time::Duration::from_secs(7199)).await;
        get(&egress, url, "wikidata").await.unwrap().unwrap();
        assert_eq!(recorded.asked().len(), 1);
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        get(&egress, url, "wikidata").await.unwrap().unwrap();
        assert_eq!(recorded.asked().len(), 2);
    }
    /// An item's pages leave out a sitelink to a redirect; its English description is trimmed,
    /// and an empty one is none.
    #[test]
    fn an_items_pages_and_description() {
        let v = serde_json::json!({"entities": {"Q3780426": {"type": "item", "id": "Q3780426",
            "descriptions": {"en": {"language": "en", "value": " British musician "}},
            "sitelinks": {
                "enwiki": {"site": "enwiki", "badges": ["Q70893996"], "url": "https://en.wikipedia.org/wiki/Richard_Colburn"},
                "dewiki": {"site": "dewiki", "badges": ["Q17437798"], "url": "https://de.wikipedia.org/wiki/Richard_Colburn"}}}}});
        let pages = wikidata::parse_pages(&v).unwrap();
        assert_eq!(pages.description.as_deref(), Some("British musician"));
        assert_eq!(
            pages.sitelinks.keys().collect::<Vec<_>>(),
            ["dewiki"],
            "a redirect's page is another's"
        );
        let v = serde_json::json!({"entities": {"Q1": {"type": "item", "id": "Q1", "descriptions": {"en": {"value": "  "}}}}});
        assert_eq!(wikidata::parse_pages(&v), Some(Default::default()));
        let v = serde_json::json!({"entities": {"Q1": {"id": "Q1", "missing": ""}}});
        assert_eq!(wikidata::parse_pages(&v), None);
    }

    /// A page's link holds the value its property's URL template has in place of `$1`: in the
    /// path (decoded, with or without a trailing slash, on either scheme, with or without
    /// `www.`) or in a named query parameter (whatever else the query holds).
    #[test]
    fn a_template_gives_back_the_value_a_link_holds() {
        let value = wikidata::template_value;
        let rotten = "https://www.rottentomatoes.com/$1";
        for uri in [
            "https://www.rottentomatoes.com/m/1009113-halloween",
            "http://rottentomatoes.com/m/1009113-halloween/",
            "https://WWW.RottenTomatoes.com/m/1009113-halloween?utm_source=x",
        ] {
            assert_eq!(
                value(rotten, uri).as_deref(),
                Some("m/1009113-halloween"),
                "{uri}"
            );
        }
        assert_eq!(
            value(
                "https://www.mobygames.com/game/$1/",
                "https://www.mobygames.com/game/73001/"
            )
            .as_deref(),
            Some("73001")
        );
        assert_eq!(
            value(
                "https://www.pcgamingwiki.com/wiki/$1",
                "https://www.pcgamingwiki.com/wiki/The_Witcher_3:_Wild_Hunt"
            )
            .as_deref(),
            Some("The_Witcher_3:_Wild_Hunt")
        );
        assert_eq!(
            value(
                "https://www.google.com/maps?cid=$1",
                "https://www.google.com/maps?hl=de&cid=10222232094831998944"
            )
            .as_deref(),
            Some("10222232094831998944")
        );
        for (template, uri) in [
            (rotten, "https://www.rottentomatoes.com/"),
            (rotten, "https://rottentomatoes.example/m/x"),
            (rotten, "https://www.rottentomatoes.com:8443/m/x"),
            (rotten, "https://:secret@www.rottentomatoes.com/m/x"),
            (
                "https://www.google.com/maps?cid=$1",
                "https://www.google.com/maps?q=Paris",
            ),
            (
                "https://www.google.com/maps?cid=$1",
                "https://www.google.com/search?cid=1",
            ),
            ("https://mubi.com/films/$1", "https://mubi.com/en/films/1"),
            (
                "https://letterboxd.com/film/$1/",
                "ftp://letterboxd.com/film/x/",
            ),
        ] {
            assert_eq!(value(template, uri), None, "{uri}");
        }
    }

    /// Two items carrying one Android package: TextSecure, "replaced by" Signal, and Signal,
    /// which "replaces" it. The successor is the package's item; either statement alone is
    /// enough, and two items unrelated by succession stay ambiguous.
    #[test]
    fn a_successor_wins_over_the_item_it_replaces() {
        let package = "org.thoughtcrime.securesms";
        let entity = |q: &str, extra: serde_json::Value| {
            let mut claims = serde_json::json!({"P3418": [{"rank": "normal", "mainsnak": {
                "snaktype": "value", "datatype": "external-id", "datavalue": {"value": package}}}]});
            for (p, v) in extra.as_object().unwrap() {
                claims[p] = serde_json::json!([{"rank": "normal", "mainsnak": {"snaktype": "value",
                    "datatype": "wikibase-item", "datavalue": {"value": {"entity-type": "item", "id": v}}}}]);
            }
            (
                q.to_owned(),
                serde_json::json!({"type": "item", "id": q, "claims": claims}),
            )
        };
        let found = |old: serde_json::Value, new: serde_json::Value| {
            let (a, b) = (entity("Q15871857", old), entity("Q19718090", new));
            let v = serde_json::json!({"entities": {a.0: a.1, b.0: b.1}});
            wikidata::verified(wikidata::parse_entities(&v), "P3418", package)
        };
        let signal =
            |f: &wikidata::Found| matches!(f, wikidata::Found::One(i) if i.qid == "Q19718090");
        let both = found(
            serde_json::json!({"P1366": "Q19718090"}),
            serde_json::json!({"P1365": "Q15871857"}),
        );
        assert!(signal(&both), "{both:?}");
        let replaced_by = found(
            serde_json::json!({"P1366": "Q19718090"}),
            serde_json::json!({}),
        );
        assert!(signal(&replaced_by), "{replaced_by:?}");
        let replaces = found(
            serde_json::json!({}),
            serde_json::json!({"P1365": "Q15871857"}),
        );
        assert!(signal(&replaces), "{replaces:?}");
        let unrelated = found(serde_json::json!({}), serde_json::json!({}));
        assert_eq!(unrelated, wikidata::Found::Ambiguous(2));
        // A successor named outside the candidates decides nothing.
        let elsewhere = found(serde_json::json!({"P1366": "Q42"}), serde_json::json!({}));
        assert_eq!(elsewhere, wikidata::Found::Ambiguous(2));
    }

    /// Items over the cap together are read one by one, so one never sinks the other's answer;
    /// one over it alone is no answer (its refusal).
    #[tokio::test(start_paused = true)]
    async fn items_over_the_cap_together_are_read_alone() {
        let search = wikidata::search_lookup("P4983", "1396").unwrap();
        let both = wikidata::entities_lookup(&["Q1".into(), "Q2".into()]);
        let (one, two) = (
            wikidata::entities_lookup(&["Q1".into()]),
            wikidata::entities_lookup(&["Q2".into()]),
        );
        let item = |q: &str, v: &str| {
            serde_json::to_vec(
                &serde_json::json!({"entities": {q: {"type": "item", "id": q,
                "claims": {"P4983": [{"rank": "normal", "mainsnak": {"snaktype": "value",
                    "datatype": "external-id", "datavalue": {"value": v}}}]}}}}),
            )
            .unwrap()
        };
        let hits = br#"{"query":{"search":[{"title":"Q1"},{"title":"Q2"}]}}"#.to_vec();
        let (egress, recorded) = crate::sources::fixture::egress(vec![
            (&search, 200, "application/json", hits.clone()),
            (&both, 200, "!too-large", vec![]),
            (&one, 200, "application/json", item("Q1", "1396")),
            (&two, 200, "application/json", item("Q2", "9999")),
        ]);
        let found = wikidata::item_with(&egress, "P4983", "1396").await.unwrap();
        assert!(
            matches!(&found, wikidata::Found::One(i) if i.qid == "Q1"),
            "{found:?}"
        );
        assert!(recorded.asked().contains(&both), "{:?}", recorded.asked());
        // Q2 over the cap alone: the search can't be verified.
        let (egress, _) = crate::sources::fixture::egress(vec![
            (&search, 200, "application/json", hits),
            (&both, 200, "!too-large", vec![]),
            (&one, 200, "application/json", item("Q1", "1396")),
            (&two, 200, "!too-large", vec![]),
        ]);
        let error = wikidata::item_with(&egress, "P4983", "1396")
            .await
            .unwrap_err();
        assert!(crate::resolver::egress::over_cap(&error), "{error:#}");
    }

    /// A search that found more items than it returned is ambiguous, even when only one of the
    /// returned items verifies: the others went unread.
    #[tokio::test(start_paused = true)]
    async fn more_hits_than_returned_are_ambiguous() {
        let search = wikidata::search_lookup("P4983", "1396").unwrap();
        let one = wikidata::entities_lookup(&["Q1".into()]);
        let item = serde_json::to_vec(&serde_json::json!({"entities": {"Q1": {"type": "item",
            "id": "Q1", "claims": {"P4983": [{"rank": "normal", "mainsnak": {"snaktype": "value",
            "datatype": "external-id", "datavalue": {"value": "1396"}}}]}}}}))
        .unwrap();
        let answer = |total: usize| {
            serde_json::to_vec(
                &serde_json::json!({"query": {"searchinfo": {"totalhits": total},
                "search": [{"title": "Q1"}]}}),
            )
            .unwrap()
        };
        for (total, expected) in [
            (1, None),
            (wikidata::SEARCH_LIMIT, None),
            (wikidata::SEARCH_LIMIT + 1, Some(wikidata::SEARCH_LIMIT + 1)),
        ] {
            let (egress, _) = crate::sources::fixture::egress(vec![
                (&search, 200, "application/json", answer(total)),
                (&one, 200, "application/json", item.clone()),
            ]);
            let found = wikidata::item_with(&egress, "P4983", "1396").await.unwrap();
            match expected {
                None => assert!(
                    matches!(&found, wikidata::Found::One(i) if i.qid == "Q1"),
                    "{total}: {found:?}"
                ),
                Some(n) => assert_eq!(found, wikidata::Found::Ambiguous(n), "{total}"),
            }
        }
    }

    /// Wikidata's `maxlag` comes with 200: the answer is busy, and the next ask fetches again
    /// instead of reading it from the cache for an hour.
    #[tokio::test(start_paused = true)]
    async fn a_busy_answer_is_asked_again() {
        let url = wikidata::search_lookup("P4983", "1396").unwrap();
        let (egress, recorded) = crate::sources::fixture::egress(vec![(
            &url,
            200,
            "application/json",
            br#"{"error":{"code":"maxlag","info":"Waiting for a database server"}}"#.to_vec(),
        )]);
        for _ in 0..2 {
            let error = wikidata::item_with(&egress, "P4983", "1396")
                .await
                .unwrap_err();
            assert!(error.downcast_ref::<RetryLater>().is_some(), "{error:#}");
            tokio::time::advance(std::time::Duration::from_secs(2)).await;
        }
        assert_eq!(recorded.asked().len(), 2);
    }
    /// Spellings one over a full request leave a request of one link, which MusicBrainz answers
    /// as the single lookup (no `urls` list): the link is found, as in a batch.
    #[tokio::test(start_paused = true)]
    async fn a_trailing_batch_of_one_link_is_read_as_the_single_lookup() {
        let recording = "9f9cf187-d6f9-437f-9d98-d59cdbd52757";
        // Two Apple Music links (each asked under every storefront) and eleven others: one
        // spelling more than a request takes.
        let mut links: Vec<String> = vec![
            "https://music.apple.com/album/1097861387".into(),
            "https://music.apple.com/album/1440650428".into(),
        ];
        links.extend((0..11).map(|n| format!("https://tidal.com/track/10000{n:02}")));
        let spellings: Vec<String> = links
            .iter()
            .flat_map(|l| crate::music::hub_spellings(l))
            .collect();
        assert_eq!(spellings.len(), musicbrainz::URL_BATCH + 1);
        let last = links.last().unwrap().clone();
        assert_eq!(spellings.last(), Some(&last));
        let batch =
            musicbrainz::urls_lookup(musicbrainz::BASE, &spellings[..musicbrainz::URL_BATCH]);
        let single = musicbrainz::url_lookup(musicbrainz::BASE, &last);
        let (egress, recorded) = crate::sources::fixture::egress(vec![
            (
                &batch,
                200,
                "application/json",
                br#"{"url-offset":0,"url-count":0,"urls":[]}"#.to_vec(),
            ),
            (
                &single,
                200,
                "application/json",
                serde_json::to_vec(&serde_json::json!({"resource": last, "relations": [
                    {"type": "streaming", "target-type": "recording", "ended": false,
                     "recording": {"id": recording}}
                ]}))
                .unwrap(),
            ),
        ]);
        let found = musicbrainz::urls(&egress, musicbrainz::BASE, &links)
            .await
            .unwrap();
        assert_eq!(recorded.asked(), [batch.clone(), single.clone()]);
        assert_eq!(found.len(), links.len());
        assert!(found[..links.len() - 1].iter().all(Option::is_none));
        assert_eq!(
            found.last().unwrap().as_ref().map(|t| t.targets.clone()),
            Some(vec![(MbKind::Recording, recording.to_owned())])
        );
    }
    fn fixture(name: &str) -> Value {
        let path = format!("{}/tests/fixtures/hubs/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    /// Wikidata sends a rate limit as a 200 with an `error`: busy, never "no item".
    #[test]
    fn a_wikidata_error_sent_with_200_is_busy() {
        let answer = |body: &str| Fetched {
            retry_after_secs: 5,
            ..Fetched::answer(
                url::Url::parse("https://www.wikidata.org/w/api.php").unwrap(),
                200,
                "application/json".into(),
                body.as_bytes().to_vec(),
            )
        };
        let limited = answer(r#"{"error":{"code":"ratelimited","info":"slow down"}}"#);
        let err = json(&limited, "wikidata").unwrap_err();
        assert!(err.downcast_ref::<RetryLater>().is_some(), "{err:#}");
        let unknown = answer(r#"{"error":{"code":"no-such-entity","id":"Q0"}}"#);
        assert!(json(&unknown, "wikidata").unwrap().is_some());
        assert!(json(&limited, "musicbrainz").unwrap().is_some());
    }
    /// A 410 is an error for every caller, as before, of its own type ([`Gone`]) so that the music
    /// enrichment alone can read it as gone; a 404 is no answer.
    #[test]
    fn a_hubs_410_is_gone_and_still_an_error() {
        let answer = |status: u16| Fetched {
            retry_after_secs: 0,
            ..Fetched::answer(
                url::Url::parse("https://musicbrainz.org/ws/2/artist/x").unwrap(),
                status,
                "application/json".into(),
                b"{}".to_vec(),
            )
        };
        for hub in ["musicbrainz", "wikidata"] {
            let err = json(&answer(410), hub).unwrap_err();
            assert!(err.downcast_ref::<Gone>().is_some(), "{err:#}");
            assert_eq!(err.to_string(), format!("{hub} answered 410"));
            assert!(json(&answer(404), hub).unwrap().is_none());
            let other = json(&answer(403), hub).unwrap_err();
            assert!(other.downcast_ref::<Gone>().is_none(), "{other:#}");
        }
    }

    /// The archive's redirect names the release a cover is of only when it is written exactly
    /// as archive.org writes a front cover's 500-pixel thumbnail; the card's image is then that
    /// release's `front-500` on the archive's own host. A release's cover is its own file only.
    #[test]
    fn a_cover_is_the_release_its_redirect_names() {
        const RG: &str = "8e8a594f-2175-38c7-a871-abb68ec363e7";
        const R: &str = "e7ba3cb7-a074-45ee-870f-3baeb6d3e8bf";
        let file = |item: &str, name: &str| format!("https://archive.org/download/{item}/{name}");
        let recorded = file(
            &format!("mbid-{R}"),
            &format!("mbid-{R}-12708426541_thumb500.jpg"),
        );
        assert_eq!(cover_art::redirect_release(&recorded).as_deref(), Some(R));
        let upper = R.to_ascii_uppercase();
        for refused in [
            recorded.replace("https:", "http:"),
            recorded.replace("archive.org", "evil.example"),
            recorded.replace("archive.org", "ia800.us.archive.org"),
            recorded.replace("archive.org/", "archive.org:8443/"),
            format!("{recorded}?x=1"),
            recorded.replace("_thumb500", "_thumb250"),
            recorded.replace("12708426541", "12708426541a"),
            recorded.replace("12708426541", ""),
            file(
                &format!("mbid-{R}"),
                "mbid-00000000-0000-4000-8000-000000000001-1_thumb500.jpg",
            ),
            file(
                &format!("mbid-{upper}"),
                &format!("mbid-{upper}-1_thumb500.jpg"),
            ),
            format!("https://archive.org/download/mbid-{R}/x/mbid-{R}-1_thumb500.jpg"),
            "not a url".to_owned(),
        ] {
            assert_eq!(cover_art::redirect_release(&refused), None, "{refused}");
        }
        let answer = |status: u16, location: Option<&str>| Fetched {
            retry_after_secs: 120,
            location: location.map(str::to_owned),
            ..Fetched::answer(
                url::Url::parse("https://coverartarchive.org/x").unwrap(),
                status,
                "text/plain".into(),
                vec![],
            )
        };
        let front = cover_art::read_front(MbKind::ReleaseGroup, RG, &answer(307, Some(&recorded)))
            .unwrap()
            .unwrap();
        assert_eq!(
            front,
            cover_art::Front {
                image: format!("https://coverartarchive.org/release/{R}/front-500"),
                release: R.to_owned(),
            }
        );
        // A release's cover is its own file, never another release's.
        assert!(cover_art::read_front(MbKind::Release, RG, &answer(307, Some(&recorded))).is_err());
        assert!(
            cover_art::read_front(MbKind::Release, R, &answer(307, Some(&recorded)))
                .unwrap()
                .is_some()
        );
        for none in [answer(404, None), answer(410, None)] {
            assert!(cover_art::read_front(MbKind::ReleaseGroup, RG, &none)
                .unwrap()
                .is_none());
        }
        // An answer that proves nothing is an error (the stored cover stays), not a retry.
        for unclear in [
            answer(200, None),
            answer(403, None),
            answer(307, None),
            answer(307, Some("https://example.org/cover.jpg")),
        ] {
            let err = cover_art::read_front(MbKind::ReleaseGroup, RG, &unclear).unwrap_err();
            assert!(err.downcast_ref::<RetryLater>().is_none(), "{err:#}");
        }
        for busy in [429, 503] {
            let err =
                cover_art::read_front(MbKind::ReleaseGroup, RG, &answer(busy, None)).unwrap_err();
            assert_eq!(err.downcast_ref::<RetryLater>().unwrap().seconds, 120);
        }
        // Only releases and release groups have covers, by a canonical MBID.
        assert_eq!(
            cover_art::front_500(MbKind::ReleaseGroup, &RG.to_ascii_uppercase()).as_deref(),
            Some("https://coverartarchive.org/release-group/8e8a594f-2175-38c7-a871-abb68ec363e7/front-500")
        );
        assert_eq!(cover_art::front_500(MbKind::Recording, RG), None);
        assert_eq!(cover_art::front_500(MbKind::Artist, RG), None);
        assert_eq!(cover_art::front_500(MbKind::Release, "8e8a594f"), None);
    }

    /// A rating needs a vote and a value within 0 to 5; a release's answer nests its release
    /// group's rating, which is not the release's.
    #[test]
    fn a_rating_needs_votes_and_a_value_in_range() {
        let entity = |kind: MbKind, rating: Value| {
            let mut v =
                serde_json::json!({"id": "8e8a594f-2175-38c7-a871-abb68ec363e7", "title": "T"});
            v["rating"] = rating;
            musicbrainz::parse_entity(kind, &v).unwrap().about.rating
        };
        use serde_json::json;
        assert_eq!(
            entity(
                MbKind::ReleaseGroup,
                json!({"value": 4.45, "votes-count": 43})
            ),
            Some(musicbrainz::Rating {
                value: 4.45,
                votes: 43
            })
        );
        for kind in [MbKind::Artist, MbKind::Recording] {
            assert!(entity(kind, json!({"value": 5, "votes-count": 1})).is_some());
        }
        for none in [
            json!({"value": null, "votes-count": 0}),
            json!({"value": 4.0, "votes-count": 0}),
            json!({"value": null, "votes-count": 3}),
            json!({"value": 5.5, "votes-count": 3}),
            json!({"value": -1, "votes-count": 3}),
            json!({"value": "4", "votes-count": 3}),
            json!({"votes-count": 3}),
            Value::Null,
        ] {
            assert_eq!(entity(MbKind::ReleaseGroup, none.clone()), None, "{none}");
        }
        assert_eq!(
            entity(MbKind::Release, json!({"value": 4.45, "votes-count": 43})),
            None
        );
        let release = json!({"id": "4c8af71f-5746-4981-92d7-0d6c64db1155", "title": "T",
            "release-group": {"id": "8e8a594f-2175-38c7-a871-abb68ec363e7",
                              "rating": {"value": 4.45, "votes-count": 43}},
            "cover-art-archive": {"front": true, "darkened": false}});
        let release = musicbrainz::parse_entity(MbKind::Release, &release).unwrap();
        assert_eq!(release.about.rating, None);
        assert!(release.about.cover_art_front);
    }

    /// The Cover Art Archive shows a release's front cover when MusicBrainz says it has one that
    /// is not darkened; only a release's answer says so.
    #[test]
    fn a_release_says_whether_the_archive_shows_its_front_cover() {
        use serde_json::json;
        let front = |kind: MbKind, caa: Value| {
            let v = json!({"id": "4c8af71f-5746-4981-92d7-0d6c64db1155", "title": "T",
                           "cover-art-archive": caa});
            musicbrainz::parse_entity(kind, &v)
                .unwrap()
                .about
                .cover_art_front
        };
        assert!(front(
            MbKind::Release,
            json!({"front": true, "darkened": false, "count": 2})
        ));
        assert!(!front(MbKind::Release, json!({"front": false, "count": 1})));
        assert!(!front(
            MbKind::Release,
            json!({"front": true, "darkened": true})
        ));
        assert!(!front(MbKind::Release, Value::Null));
        assert!(!front(MbKind::ReleaseGroup, json!({"front": true})));
    }

    /// The Wikidata item an entity's relations name: one item, however often; several, or
    /// only links to no item, are unclear; no relation is none.
    #[test]
    fn an_entitys_own_item_is_one_item_link() {
        let rel = |kind: &str, url: &str| musicbrainz::UrlRelation {
            kind: kind.into(),
            url: url.into(),
        };
        use musicbrainz::{own_item, OwnItem};
        let one = rel("wikidata", "https://www.wikidata.org/wiki/Q283221");
        assert_eq!(
            own_item(std::slice::from_ref(&one)),
            OwnItem::Item("Q283221".into())
        );
        assert_eq!(
            own_item(&[
                one.clone(),
                rel("wikidata", "https://m.wikidata.org/wiki/Q283221"),
                rel("wikidata", "https://www.wikidata.org/wiki/Property:P18"),
            ]),
            OwnItem::Item("Q283221".into())
        );
        assert_eq!(
            own_item(&[one, rel("wikidata", "https://www.wikidata.org/wiki/Q1")]),
            OwnItem::Unclear
        );
        for malformed in [
            "https://www.wikidata.org/wiki/Property:P18",
            "https://www.wikidata.org/wiki/Q0283221",
            "https://example.org/wiki/Q283221",
            "https://www.wikidata.org/wiki/L1",
        ] {
            assert_eq!(
                own_item(&[rel("wikidata", malformed)]),
                OwnItem::Unclear,
                "{malformed}"
            );
        }
        assert_eq!(
            own_item(&[rel("discogs", "https://www.wikidata.org/wiki/Q283221")]),
            OwnItem::None
        );
    }

    #[test]
    fn keys_take_only_canonical_identifiers() {
        let id = "9f9cf187-d6f9-437f-9d98-d59cdbd52757";
        assert_eq!(
            key::mb(MbKind::Recording, id).as_deref(),
            Some("mb:recording:9f9cf187-d6f9-437f-9d98-d59cdbd52757")
        );
        assert_eq!(
            key::mb(MbKind::ReleaseGroup, &id.to_ascii_uppercase()).as_deref(),
            Some("mb:release-group:9f9cf187-d6f9-437f-9d98-d59cdbd52757")
        );
        for bad in [
            "",
            "9f9cf187d6f9437f9d98d59cdbd52757",
            "9f9cf187-d6f9-437f-9d98-d59cdbd5275g",
            "{9f9cf187-d6f9-437f-9d98-d59cdbd52757}",
        ] {
            assert!(key::mb(MbKind::Artist, bad).is_none(), "{bad}");
        }
        assert_eq!(
            key::wikidata("Q202996").as_deref(),
            Some("wikidata:Q202996")
        );
        for bad in [
            "Q",
            "Q0",
            "Q012",
            "q202996",
            "P436",
            "Q202996 ",
            "Q1234567890123",
        ] {
            assert!(key::wikidata(bad).is_none(), "{bad}");
        }
        // Every key a constructor builds is a key the store accepts.
        assert!(crate::also_on::valid_key(
            &key::mb(MbKind::ReleaseGroup, id).unwrap()
        ));
        assert!(crate::also_on::valid_key(&key::wikidata("Q42").unwrap()));
    }

    #[test]
    fn musicbrainz_url_entity_and_release_parsers() {
        let track = musicbrainz::parse_url(&fixture("mb-url-spotify-track.json"));
        assert_eq!(
            track.targets,
            [(
                MbKind::Recording,
                "9f9cf187-d6f9-437f-9d98-d59cdbd52757".to_owned()
            )]
        );
        let album = musicbrainz::parse_url(&fixture("mb-url-spotify-album.json"));
        assert_eq!(album.targets[0].0, MbKind::Release);
        let recording =
            musicbrainz::parse_entity(MbKind::Recording, &fixture("mb-recording.json")).unwrap();
        assert_eq!(recording.isrcs, ["GBAYE9701376", "GBBKS1700108"]);
        assert!(recording
            .urls
            .iter()
            .any(|u| u.url == "https://www.deezer.com/track/138539973"));
        let release =
            musicbrainz::parse_entity(MbKind::Release, &fixture("mb-release.json")).unwrap();
        assert_eq!(release.barcode.as_deref(), Some("634904078164"));
        let search = serde_json::json!({"releases": [
            {"id": "70477949-9da4-4fb3-ba60-268ff6f3a62c", "barcode": "4018939306052"},
            {"id": "11111111-2222-4333-8444-555555555555", "barcode": "4018939306052"},
            {"id": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee", "barcode": "4018939306069"},
            {"id": "99999999-8888-4777-8666-555555555555", "barcode": "018939306052"}
        ]});
        assert_eq!(
            musicbrainz::parse_barcode(&search, "4018939306052"),
            [
                "11111111-2222-4333-8444-555555555555",
                "70477949-9da4-4fb3-ba60-268ff6f3a62c"
            ]
        );
        assert!(
            musicbrainz::barcode_lookup("https://musicbrainz.org/ws/2", "0196874054246")
                .contains("barcode%3A%280196874054246+OR+196874054246%29")
        );
        assert_eq!(
            release.release_group.as_deref(),
            Some("b1392450-e666-3926-a536-22c65f834433")
        );
        assert!(release
            .urls
            .iter()
            .any(|u| u.url == "https://radiohead.bandcamp.com/album/ok-computer"));
        let group =
            musicbrainz::parse_entity(MbKind::ReleaseGroup, &fixture("mb-release-group.json"))
                .unwrap();
        assert!(group.urls.iter().all(|u| !u.url.is_empty()));
        assert!(musicbrainz::url_lookup(
            musicbrainz::BASE,
            "https://open.spotify.com/track/x?si=1&a=b"
        )
        .contains("resource=https%3A%2F%2Fopen.spotify.com%2Ftrack%2Fx%3Fsi%3D1%26a%3Db"));
    }

    /// A video recording's song: the one recording that names it its music video, never one of
    /// two, an ended relation, another video, another relation type or direction, nor any song
    /// of a recording that is no video.
    #[test]
    fn a_music_video_names_its_one_song() {
        use musicbrainz::parse_song_of_video as song;
        let queen = fixture("mb-recording-rels-3eea5cf7.json");
        assert_eq!(
            song(&queen).as_deref(),
            Some("b1a9c0e9-d987-4042-ae91-78d6a3267d69")
        );
        assert_eq!(song(&fixture("mb-recording-rels-031fa5fa.json")), None);
        let with = |edit: &dyn Fn(&mut Value)| {
            let mut v = queen.clone();
            edit(&mut v);
            song(&v)
        };
        assert_eq!(with(&|v| v["video"] = false.into()), None);
        assert_eq!(with(&|v| v["relations"][0]["ended"] = true.into()), None);
        assert_eq!(
            with(&|v| v["relations"][0]["recording"]["video"] = true.into()),
            None
        );
        assert_eq!(
            with(&|v| v["relations"][0]["direction"] = "forward".into()),
            None
        );
        assert_eq!(with(&|v| v["relations"][0]["type"] = "remix".into()), None);
        // The video itself, or a target that is no recording, is no song.
        assert_eq!(
            with(&|v| v["relations"][0]["recording"]["id"] =
                "3eea5cf7-feba-49bc-be94-1b155dbcb165".into()),
            None
        );
        assert_eq!(
            with(&|v| v["relations"][0]["target-type"] = "work".into()),
            None
        );
        // The same song named twice is still one song.
        assert!(with(&|v| {
            let again = v["relations"][0].clone();
            v["relations"].as_array_mut().unwrap().push(again);
        })
        .is_some());
    }

    #[test]
    fn wikidata_best_rank_ids_sitelinks_and_ambiguity() {
        let items = wikidata::parse_entities(&fixture("wd-entities.json"));
        assert_eq!(
            items.iter().map(|i| i.qid.as_str()).collect::<Vec<_>>(),
            ["Q202996", "Q33328630"]
        );
        let ok = &items[0];
        assert_eq!(ok.id("P436"), ["b1392450-e666-3926-a536-22c65f834433"]);
        assert_eq!(
            ok.sitelinks.get("enwiki").map(String::as_str),
            Some("https://en.wikipedia.org/wiki/OK_Computer")
        );
        assert!(ok.id("P31").is_empty(), "items are not external IDs");
        // Both items carry the release group at normal rank: no item is chosen.
        assert_eq!(
            wikidata::verified(
                items.clone(),
                "P436",
                "b1392450-e666-3926-a536-22c65f834433"
            ),
            wikidata::Found::Ambiguous(2)
        );
        assert_eq!(
            wikidata::verified(items.clone(), "P2205", "2fGCAYUMssLKiUAoNdxGLx"),
            wikidata::Found::One(Box::new(items[0].clone()))
        );
        // Byte for byte: a different case is another ID.
        assert_eq!(
            wikidata::verified(items, "P2205", "2FGCAYUMSSLKIUAONDXGLX"),
            wikidata::Found::None
        );
        assert_eq!(
            wikidata::parse_search(&fixture("wd-search-p436.json")),
            ["Q202996", "Q33328630"]
        );
        // The search syntax only carries plain IDs.
        assert!(wikidata::search_lookup("P436", "a b").is_none());
        assert!(wikidata::search_lookup("P0436", "x").is_none());
        assert!(wikidata::search_lookup("P436", "b1392450-e666").is_some());
        assert!(wikidata::search_lookup("P8013", "shows/breaking-bad")
            .unwrap()
            .contains("haswbstatement%3AP8013%3Dshows%2Fbreaking-bad"));
    }

    #[test]
    fn a_deprecated_claim_never_counts_and_preferred_wins() {
        let v = serde_json::json!({"entities":{"Q1":{"type":"item","id":"Q1","claims":{
            "P1":[{"rank":"deprecated","mainsnak":{"snaktype":"value","datatype":"external-id","datavalue":{"value":"old"}}},
                  {"rank":"normal","mainsnak":{"snaktype":"value","datatype":"external-id","datavalue":{"value":"n"}}}],
            "P2":[{"rank":"preferred","mainsnak":{"snaktype":"value","datatype":"external-id","datavalue":{"value":"best"}}},
                  {"rank":"normal","mainsnak":{"snaktype":"value","datatype":"external-id","datavalue":{"value":"other"}}}],
            "P3":[{"rank":"normal","mainsnak":{"snaktype":"novalue","datatype":"external-id"}}]}},
            "Q2":{"id":"Q2","missing":""}}});
        let items = wikidata::parse_entities(&v);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id("P1"), ["n"]);
        assert_eq!(items[0].id("P2"), ["best"]);
        assert!(items[0].id("P3").is_empty());
    }

    /// One best-rank rule for every Wikidata reader: preferred statements when any is, else
    /// normal ones (a statement without a rank is normal), never deprecated; value snaks only.
    /// And one "the value" rule: of the valid values, exactly one distinct; two valid values are
    /// a tie, which nothing breaks.
    #[test]
    fn one_best_rank_and_one_single_value_rule() {
        let claim = |rank: Option<&str>, snak: &str, value: &str| {
            let mut c =
                serde_json::json!({"mainsnak": {"snaktype": snak, "datavalue": {"value": value}}});
            if let Some(rank) = rank {
                c["rank"] = rank.into();
            }
            c
        };
        let values = |claims: Vec<Value>| -> Vec<String> {
            wikidata::best(&Value::Array(claims))
                .into_iter()
                .filter_map(|s| s["datavalue"]["value"].as_str().map(str::to_owned))
                .collect()
        };
        let (p, n, d) = (Some("preferred"), Some("normal"), Some("deprecated"));
        // Preferred over normal, whatever the order.
        assert_eq!(
            values(vec![
                claim(n, "value", "a"),
                claim(p, "value", "b"),
                claim(n, "value", "c")
            ]),
            ["b"]
        );
        // No preferred: every normal one, in order; a statement without a rank is normal.
        assert_eq!(
            values(vec![
                claim(n, "value", "a"),
                claim(None, "value", "b"),
                claim(d, "value", "c")
            ]),
            ["a", "b"]
        );
        // Deprecated alone counts for nothing, nor does a preferred `novalue` or `somevalue`
        // give way to the normal ones.
        assert!(values(vec![claim(d, "value", "old")]).is_empty());
        assert!(values(vec![claim(p, "novalue", ""), claim(n, "value", "a")]).is_empty());
        assert!(wikidata::best(&Value::Null).is_empty());
        // The single value: one, the same value twice (one), a tie of two (none), a valid one
        // beside an invalid one (the valid one), and one invalid (none).
        let digits = |v: &&str| v.bytes().all(|b| b.is_ascii_digit());
        assert_eq!(wikidata::single(["1"], digits), Some("1"));
        assert_eq!(wikidata::single(["1", "1"], digits), Some("1"));
        assert_eq!(wikidata::single(["1", "2"], digits), None);
        assert_eq!(wikidata::single(["x", "1"], digits), Some("1"));
        assert_eq!(wikidata::single(["x"], digits), None);
        assert_eq!(wikidata::single(Vec::<&str>::new(), digits), None);
        // "Names this value alone" by the same rule: the value at hand, the same value twice, an
        // invalid value beside it (alone), another valid value (not alone), none.
        let digit = |v: &str| v.bytes().all(|b| b.is_ascii_digit());
        assert!(wikidata::only(["1"], "1", digit));
        assert!(wikidata::only(["1", "1"], "1", digit));
        assert!(wikidata::only(["1", "x"], "1", digit));
        assert!(!wikidata::only(["1", "2"], "1", digit));
        assert!(!wikidata::only(["2"], "1", digit));
        assert!(!wikidata::only(Vec::<&str>::new(), "1", digit));
        // Every reader follows it: the files of a claim list, the classes of an item.
        let files = serde_json::json!({"claims": {"P18": [
            {"mainsnak": {"snaktype": "value", "datatype": "commonsMedia", "datavalue": {"value": "a.jpg"}}},
            {"rank": "deprecated", "mainsnak": {"snaktype": "value", "datatype": "commonsMedia", "datavalue": {"value": "b.jpg"}}}
        ]}});
        assert_eq!(wikidata::parse_files(&files, "P18"), ["a.jpg"]);
        let item = serde_json::json!({"entities": {"Q1": {"type": "item", "id": "Q1", "claims": {"P31": [
            {"rank": "normal", "mainsnak": {"snaktype": "value", "datavalue": {"value": {"id": "Q5"}}}},
            {"rank": "normal", "mainsnak": {"snaktype": "value", "datavalue": {"value": {"id": "Q2"}}}},
            {"rank": "deprecated", "mainsnak": {"snaktype": "value", "datavalue": {"value": {"id": "Q3"}}}}
        ]}}}});
        assert_eq!(wikidata::parse_entities(&item)[0].instance_of, ["Q5", "Q2"]);
    }

    /// No code but `wikidata::best` and `wikidata::datatype` reads a Wikidata statement (its
    /// rank, its main snak), by a field or by a JSON pointer: every reader takes its best-rank
    /// values from there. Test modules may build statements. The other `rank` and `preferred`
    /// fields read are other services' (a taxon's rank, a search row's, ROR's preferred ID).
    #[test]
    fn only_best_reads_a_statement() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let tokens = [
            r#"["rank"]"#,
            r#"get("rank")"#,
            r#""preferred""#,
            r#""deprecated""#,
            r#""mainsnak""#,
            // JSON pointers (`pointer("/claims/P1/0/mainsnak/datavalue")`, `pointer("/rank")`).
            "/mainsnak",
            r#"/rank""#,
            "/rank/",
        ];
        let others: &[(&str, &str)] = &[
            ("src/api/mod.rs", r#"["rank"]"#),
            ("src/sources/gbif.rs", r#"["rank"]"#),
            ("src/sources/inaturalist.rs", r#"["rank"]"#),
            ("src/sources/ror.rs", r#""preferred""#),
        ];
        // `text` without its `#[cfg(test)]` modules (`mod x {`, at any depth) and the helpers
        // whose first lines are named: each from its line to the line that closes it, the first
        // one after it that is its indent and `}` (as rustfmt writes them).
        let code = |text: &str, helpers: &[&str]| -> String {
            let mut starts: Vec<usize> = text
                .match_indices("#[cfg(test)]")
                .map(|(at, _)| at)
                .filter(|at| {
                    let item = text[at + "#[cfg(test)]".len()..].trim_start();
                    let item = item.strip_prefix("pub ").unwrap_or(item);
                    item.starts_with("mod ")
                        && item
                            .find('{')
                            .is_some_and(|o| !item[..o].contains([';', '\n']))
                })
                .collect();
            starts.extend(helpers.iter().map(|h| text.find(h).expect(h)));
            starts.sort_unstable();
            let mut code = text.to_owned();
            for at in starts.into_iter().rev() {
                let line = code[..at].rfind('\n').map_or(0, |n| n + 1);
                let close = format!("\n{}}}\n", &code[line..at]);
                let end = code[at..].find(&close).expect("a closed block") + at + close.len();
                code.replace_range(line..end - 1, "");
            }
            code
        };
        let mut stack = vec![root.join("src")];
        let mut found = vec![];
        let mut read_hubs = false;
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap() {
                let path = e.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !path.extension().is_some_and(|x| x == "rs") || path.ends_with("tests.rs") {
                    continue;
                }
                let name = path.strip_prefix(root).unwrap().display().to_string();
                let text = std::fs::read_to_string(&path).unwrap();
                let helpers: &[&str] = if name == "src/hubs.rs" {
                    read_hubs = true;
                    &["pub fn best(", "pub fn datatype("]
                } else {
                    &[]
                };
                let code = code(&text, helpers);
                for token in tokens {
                    if code.contains(token) && !others.contains(&(name.as_str(), token)) {
                        found.push(format!("{name}: {token}"));
                    }
                }
            }
        }
        assert!(read_hubs);
        assert!(found.is_empty(), "{found:#?}");
    }
}
