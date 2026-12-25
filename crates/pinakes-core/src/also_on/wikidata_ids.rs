//! The `wikidata_ids` also-on source: a shared link read back to the Wikidata item whose
//! identifier it names, so links of one thing on different services join one group.
//!
//! A link joins when it is the page an identifier property's formatter URL (`P1630`) makes of a
//! value, the property names one item per value (a distinct-values constraint), and exactly one
//! item carries that value as its only best-rank value of the property (`hubs::wikidata::item_with`
//! and `only_value`). The link then takes that item's key `wikidata:Q…`; it is a group member of
//! its own (its card, link and tags stay its own) and lists the group's other shared links as Also
//! on. Nothing else: no derived link, no fact, and no other source starts from its key
//! ([`crate::also_on::JOIN_ONLY`]): the link gains no row nobody shared.
//!
//! The properties and their formatter URLs are pinned in `data/wikidata-id-properties.json`
//! (`scripts/wikidata-id-properties`). Properties another source reads a link of are left to that
//! source and its rules (places, apps, games, films, books, podcasts, music services, papers; the
//! MusicBrainz, Wikidata, Wikipedia and OpenStreetMap hosts), and so are the properties of
//! [`DENIED`].
use crate::{
    also_on::{Context, Found, Key, Source, Subject},
    hubs::wikidata,
};
use anyhow::Result;
use async_trait::async_trait;
use std::collections::{BTreeSet, HashMap};

/// The most (property, value) readings of one link that are looked up.
const READINGS: usize = 3;
/// Properties measured to name something other than the thing a link is about, or to name
/// several things: none so far (`keep-ids-1203` measurement on stable's links and a production
/// sample).
const DENIED: &[&str] = &[];
/// Pages of a property's values that Wikidata names no formatter URL for, as (property, page):
/// GBIF's taxon pages, whose keys are Catalogue of Life IDs (`P10585`). GBIF's own property of
/// them (`P14607`) is on few items. Each is a reading of its own: a link whose two readings name
/// two items joins neither.
const MORE_PAGES: &[(&str, &str)] = &[("P10585", "https://www.gbif.org/taxon/$1")];

/// One property's formatter URL, by the bare host it is on.
#[derive(Clone, Debug)]
struct Formatter {
    pid: String,
    template: String,
    /// The property's values may hold a `/` (its format constraint writes one).
    slash: bool,
}

/// The pinned table: formatter URLs by bare host (lower case, without `www.`).
fn table() -> &'static HashMap<String, Vec<Formatter>> {
    static TABLE: std::sync::OnceLock<HashMap<String, Vec<Formatter>>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let file: serde_json::Value =
            serde_json::from_str(include_str!("../../../../data/wikidata-id-properties.json"))
                .expect("data/wikidata-id-properties.json parses");
        let taken = taken();
        let mut by_host: HashMap<String, Vec<Formatter>> = HashMap::new();
        for (pid, entry) in file["properties"].as_object().into_iter().flatten() {
            if taken.contains(pid.as_str()) || DENIED.contains(&pid.as_str()) {
                continue;
            }
            let slash = entry["slash"].as_bool().unwrap_or(false);
            let formatters = entry["formatters"].as_array().into_iter().flatten();
            let more = MORE_PAGES.iter().filter(|(p, _)| p == pid);
            for template in formatters
                .filter_map(|t| t.as_str())
                .chain(more.map(|(_, page)| *page))
            {
                let Some(host) = bare_host(template).filter(|h| !hub_host(h)) else {
                    continue;
                };
                by_host.entry(host).or_default().push(Formatter {
                    pid: pid.clone(),
                    template: template.to_owned(),
                    slash,
                });
            }
        }
        for formatters in by_host.values_mut() {
            formatters.sort_by_key(|f| (number(&f.pid), f.template.clone()));
        }
        by_host
    })
}
/// The properties other sources read links of, with their own rules: theirs to decide.
fn taken() -> BTreeSet<&'static str> {
    use crate::lookups::wikidata::{APP, GAME, PLACE};
    let mut taken: BTreeSet<&'static str> = [PLACE, APP, GAME]
        .iter()
        .flat_map(|t| t.iter().map(|p| p.pid))
        .collect();
    for table in [
        crate::also_on::films::WIKIDATA,
        crate::also_on::books::WIKIDATA,
        crate::also_on::podcasts::WIKIDATA,
    ] {
        taken.extend(table.iter().map(|p| p.pid));
    }
    taken.extend(crate::music_sources::PROPERTIES.iter().map(|(p, ..)| *p));
    // Read by `wikidata` (a Discogs release), `books` (an Open Library work) and `podcasts`
    // (an Apple Podcasts show) outside their tables; a paper's DOI, arXiv, PubMed and PubMed
    // Central and OpenAlex IDs are the papers family's keys.
    taken.extend([
        "P2206", "P648", "P5842", "P356", "P818", "P698", "P932", "P10283",
    ]);
    taken
}
/// Hosts whose links another source keys by its own rules: MusicBrainz (its relations name its
/// Wikidata item), Wikidata and Wikipedia (the item's own links), OpenStreetMap (the places
/// family's `osm_wikidata` and `wikidata_osm`), DOIs (the papers family, whatever property's
/// formatter URL names `doi.org`).
fn hub_host(host: &str) -> bool {
    [
        "musicbrainz.org",
        "wikidata.org",
        "wikipedia.org",
        "openstreetmap.org",
        "doi.org",
    ]
    .iter()
    .any(|h| host == *h || host.ends_with(&format!(".{h}")))
}
fn number(pid: &str) -> u64 {
    pid.get(1..)
        .and_then(|d| d.parse().ok())
        .unwrap_or(u64::MAX)
}
fn bare_host(uri: &str) -> Option<String> {
    let host = url::Url::parse(uri).ok()?.host_str()?.to_ascii_lowercase();
    Some(
        host.trim_start_matches("www.")
            .trim_end_matches('.')
            .to_owned(),
    )
}

/// What a link reads as: each (property, value) a formatter on its host gives back, at most
/// [`READINGS`], the lowest property first. A value with a `/` counts only for a property whose
/// values may hold one. A formatter with `$1` in its path reads a link only when it renders the
/// value back to that very page (host without `www.`, path, a trailing `/` aside) with no query
/// or fragment: `facebook.com/profile.php?id=…` is no page of the value `profile.php`. No I/O.
pub fn readings(uri: &str) -> Vec<(String, String)> {
    // A root that is no web link (`gbif:species/…`, `doi:…`) reads as its web page.
    let page;
    let uri = if uri.starts_with("https://") || uri.starts_with("http://") {
        uri
    } else {
        match crate::alias::web_page(uri) {
            Some((web, _)) => {
                page = web;
                page.as_str()
            }
            None => return vec![],
        }
    };
    let Some(host) = bare_host(uri) else {
        return vec![];
    };
    let Some(formatters) = table().get(&host) else {
        return vec![];
    };
    let mut out: Vec<(String, String)> = vec![];
    for f in formatters {
        let Some(value) = wikidata::template_value(&f.template, uri) else {
            continue;
        };
        if (value.contains('/') && !f.slash)
            || value.len() > 200
            || !renders(&f.template, &value, uri)
        {
            continue;
        }
        let reading = (f.pid.clone(), value);
        if !out.contains(&reading) {
            out.push(reading);
        }
        if out.len() >= READINGS {
            break;
        }
    }
    out
}

/// Whether `template` with `value` for `$1` is the page `uri` (see [`readings`]). A query
/// template (`/path?name=$1`) is [`wikidata::template_value`]'s to check: the same path, the
/// named parameter.
fn renders(template: &str, value: &str, uri: &str) -> bool {
    let (head, _) = template.split_once("$1").unwrap_or((template, ""));
    if head.contains('?') {
        return true;
    }
    let page = |u: &str| -> Option<(String, String, bool)> {
        let u = url::Url::parse(u).ok()?;
        let path = percent_encoding::percent_decode_str(u.path())
            .decode_utf8()
            .ok()?
            .trim_end_matches('/')
            .to_owned();
        let host = u.host_str()?.to_ascii_lowercase();
        let bare = host.strip_prefix("www.").unwrap_or(&host).to_owned();
        Some((bare, path, u.query().is_some() || u.fragment().is_some()))
    };
    match (page(&template.replace("$1", value)), page(uri)) {
        (Some((host, path, _)), Some((link_host, link_path, extra))) => {
            !extra && host == link_host && path == link_path
        }
        _ => false,
    }
}

/// The `wikidata_ids` source.
pub struct WikidataIds;
#[async_trait]
impl Source for WikidataIds {
    fn id(&self) -> &'static str {
        "wikidata_ids"
    }
    fn applies(&self, subject: &Subject) -> bool {
        // A Wikidata item link is its own hub (`wikidata_item`); a link another source already
        // keyed to an item (its service's own record: `own_ids`) is left to that source.
        crate::links::wikidata::item_link(&subject.uri).is_none()
            && !subject
                .keys
                .iter()
                .any(|(key, source)| key.starts_with("wikidata:") && source != self.id())
            && !readings(&subject.uri).is_empty()
    }
    fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
        &[("wikidata", "Q42")]
    }
    async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<Found> {
        // An item over its read's cap can't be verified: no key, never a failed run.
        crate::also_on::unless_over_cap(self.read(cx, subject).await, Found::default)
    }
}
impl WikidataIds {
    async fn read(&self, cx: &Context, subject: &Subject) -> Result<Found> {
        let mut items = BTreeSet::new();
        for (pid, value) in readings(&subject.uri) {
            match wikidata::item_with(&cx.egress, &pid, &value).await? {
                // Every value counts (the formatter table has no format to leave one out by).
                wikidata::Found::One(item)
                    if wikidata::only_value(&item, &pid, &value, |_| true) =>
                {
                    items.insert(item.qid.clone());
                }
                // Several items carry it, or the one that does carries other values too: it
                // names no one item, so it joins nothing.
                wikidata::Found::One(_) | wikidata::Found::Ambiguous(_) => {
                    tracing::debug!(property = %pid, "an identifier names no one item");
                    return Ok(Found::default());
                }
                wikidata::Found::None => {}
            }
        }
        // Two readings that name two items: neither.
        let mut items = items.into_iter();
        let (Some(qid), None) = (items.next(), items.next()) else {
            return Ok(Found::default());
        };
        Ok(Found {
            keys: crate::hubs::key::wikidata(&qid)
                .map(|key| Key {
                    key,
                    via: "wikidata".into(),
                })
                .into_iter()
                .collect(),
            ..Found::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link reads back to the identifiers whose formatter URLs make it; another page on the
    /// host, a value with a `/` the property does not allow, and properties other sources read
    /// do not.
    #[test]
    fn links_read_back_to_their_identifiers() {
        assert_eq!(
            readings("https://www.gbif.org/species/5219404"),
            [("P846".to_owned(), "5219404".to_owned())]
        );
        assert!(readings("https://www.gbif.org/").is_empty());
        // A GBIF taxon's key is a Catalogue of Life ID and GBIF's own taxon ID.
        let taxon = [
            ("P10585".to_owned(), "QMKY".to_owned()),
            ("P14607".to_owned(), "QMKY".to_owned()),
        ];
        assert_eq!(readings("https://www.gbif.org/taxon/QMKY"), taxon);
        // GBIF's species and taxa are stored under their roots.
        if crate::test_support::has_sources(&["gbif"]) {
            assert_eq!(
                readings("gbif:species/5219404"),
                [("P846".to_owned(), "5219404".to_owned())]
            );
            assert_eq!(readings("gbif:taxon/QMKY"), taxon);
        }
        assert!(readings("pubky://x/pub/app/1").is_empty());
        let x = readings("https://x.com/BarackObama");
        assert!(
            x.contains(&("P2002".to_owned(), "BarackObama".to_owned())),
            "{x:?}"
        );
        assert!(
            readings("https://x.com/BarackObama/status/1").is_empty(),
            "a post is no account"
        );
        // TMDB and IMDb are the films source's, arXiv the papers family's, MusicBrainz its own.
        for uri in [
            "https://www.themoviedb.org/movie/603",
            "https://www.imdb.com/title/tt0133093/",
            "https://arxiv.org/abs/1207.7214",
            "https://musicbrainz.org/artist/5b11f4ce-a62d-471e-81fc-a69a8278c7da",
        ] {
            assert!(readings(uri).is_empty(), "{uri}");
        }
        assert!(readings("https://www.openstreetmap.org/relation/1682248").is_empty());
        let debian = readings("https://packages.debian.org/stable/vlc");
        assert!(
            debian.iter().any(|(p, v)| p == "P3442" && v == "vlc"),
            "{debian:?}"
        );
        // The properties other sources read are in the pinned file but not in the table.
        let file: serde_json::Value =
            serde_json::from_str(include_str!("../../../../data/wikidata-id-properties.json"))
                .unwrap();
        let pinned_taken = taken()
            .into_iter()
            .filter(|p| file["properties"].get(*p).is_some())
            .inspect(|pid| assert!(table().values().flatten().all(|f| f.pid != *pid), "{pid}"))
            .count();
        assert!(pinned_taken > 10, "{pinned_taken}");
        // Only the very page of a value: no query, fragment or other tail; DOIs are the papers
        // family's on any property.
        assert!(readings("https://www.gbif.org/species/5219404?locale=de").is_empty());
        assert!(readings("https://www.gbif.org/species/5219404#metrics").is_empty());
        assert!(readings("https://www.gbif.org/species/5219404/metrics").is_empty());
        assert!(readings("https://www.facebook.com/profile.php?id=4")
            .iter()
            .all(|(_, v)| v != "profile.php"));
        assert!(readings("https://doi.org/10.1101/2020.01.01.000001").is_empty());
        assert!(renders(
            "https://www.gbif.org/species/$1",
            "5219404",
            "https://gbif.org/species/5219404/"
        ));
        assert!(!renders(
            "https://site.example/$1/about",
            "v",
            "https://site.example/v"
        ));
    }
}
