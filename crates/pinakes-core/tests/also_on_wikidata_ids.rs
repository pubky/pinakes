//! The `wikidata_ids` also-on source against recorded Wikidata answers
//! (`tests/fixtures/media/wikidata_ids`): a link that is a service's page for one of Wikidata's
//! identifiers takes the one item's key, so it joins that item's group; an identifier two items
//! carry joins nothing.
mod common;

use common::media::*;
use pinakes_core::{
    also_on::{wikidata_ids::WikidataIds, Source},
    config::Config,
};

/// Whether this build reads the link as a page: a `gbif:` root only with the source that builds
/// its page.
fn has_page(uri: &str) -> bool {
    !uri.starts_with("gbif:") || pinakes_core::test_support::has_sources(&["gbif"])
}

/// A GBIF species page and its root both read as the lion's GBIF taxon key (P846), carried by
/// Q140 alone: the link's key is `wikidata:Q140`, the key of the lion's Wikipedia articles and
/// Wikidata item. No link, fact or image of its own: the link stays its own card.
#[tokio::test]
async fn a_gbif_species_joins_its_wikidata_item() {
    for uri in [
        "https://www.gbif.org/species/5219404",
        "https://gbif.org/species/5219404/",
        "gbif:species/5219404",
    ]
    .into_iter()
    .filter(|uri| has_page(uri))
    {
        let recorded = Recorded::new();
        let cx = cx(recorded.clone(), Config::default());
        let s = subject(uri, None, None);
        assert!(WikidataIds.applies(&s), "{uri}");
        let found = WikidataIds.lookup(&cx, &s).await.unwrap();
        assert_eq!(keys(&found), ["wikidata:Q140"], "{uri}");
        assert_eq!(found.keys[0].via, "wikidata");
        assert!(
            found.links.is_empty() && found.facts.is_empty(),
            "{found:?}"
        );
        assert!(recorded
            .seen()
            .iter()
            .any(|u| u.contains("haswbstatement%3AP846%3D5219404")));
    }
}

/// GBIF's page of the chanterelle by its Catalogue of Life key: Q188749 carries it as P10585 and
/// has no P14607, GBIF's own property of these keys. The page and the numbered one take the same
/// key, so they are members of one group; each is a card of its own.
#[tokio::test]
async fn a_gbif_taxon_joins_the_item_of_its_catalogue_of_life_id() {
    for uri in [
        "https://www.gbif.org/taxon/QMKY",
        "gbif:taxon/QMKY",
        "https://www.gbif.org/species/5249504",
    ]
    .into_iter()
    .filter(|uri| has_page(uri))
    {
        let recorded = Recorded::new();
        let cx = cx(recorded.clone(), Config::default());
        let s = subject(uri, None, None);
        assert!(WikidataIds.applies(&s), "{uri}");
        let found = WikidataIds.lookup(&cx, &s).await.unwrap();
        assert_eq!(keys(&found), ["wikidata:Q188749"], "{uri}");
        assert!(
            found.links.is_empty() && found.facts.is_empty(),
            "{found:?}"
        );
    }
}

/// Q25375 (Odonata) carries B6LCL as its Catalogue of Life ID, Q80066 (Anisoptera) as its GBIF
/// taxon ID: the page's two readings name two items, so it joins neither.
#[tokio::test]
async fn a_gbif_taxon_whose_two_ids_name_two_items_joins_neither() {
    let recorded = Recorded::new();
    let cx = cx(recorded.clone(), Config::default());
    let s = subject("https://www.gbif.org/taxon/B6LCL", None, None);
    let found = WikidataIds.lookup(&cx, &s).await.unwrap();
    assert!(found.keys.is_empty(), "{:?}", found.keys);
    let seen = recorded.seen().join(" ");
    for read in [
        "P10585%3DB6LCL",
        "P14607%3DB6LCL",
        "ids=Q25375",
        "ids=Q80066",
    ] {
        assert!(seen.contains(read), "{read}: {seen}");
    }
}

/// A Catalogue of Life ID on two items names no one item: the page joins neither. The same item
/// alone is joined.
#[tokio::test]
async fn a_gbif_taxon_whose_id_two_items_carry_joins_neither() {
    let api = "https://www.wikidata.org/w/api.php?action";
    for (qids, wanted) in [
        (vec!["Q900000001"], vec!["wikidata:Q900000001"]),
        (vec!["Q900000001", "Q900000002"], vec![]),
    ] {
        let hits: Vec<_> = qids
            .iter()
            .map(|q| serde_json::json!({"title": q}))
            .collect();
        let items: serde_json::Map<_, _> = qids
            .iter()
            .map(|q| {
                let item = serde_json::json!({"type": "item", "id": q, "claims": {"P10585": [{
                    "rank": "normal",
                    "mainsnak": {"snaktype": "value", "property": "P10585", "datatype": "external-id",
                        "datavalue": {"type": "string", "value": "QMKY"}}
                }]}});
                ((*q).to_owned(), item)
            })
            .collect();
        let recorded = Recorded::with_bodies(&[
            (
                &format!("{api}=query&list=search&srsearch=haswbstatement%3AP10585%3DQMKY&srlimit=5&format=json"),
                "application/json",
                serde_json::json!({"query": {"searchinfo": {"totalhits": hits.len()}, "search": hits}})
                    .to_string(),
            ),
            (
                &format!(
                    "{api}=wbgetentities&ids={}&props=claims%7Csitelinks%2Furls&format=json",
                    qids.join("%7C")
                ),
                "application/json",
                serde_json::json!({ "entities": items }).to_string(),
            ),
        ]);
        let cx = cx(recorded, Config::default());
        let s = subject("https://www.gbif.org/taxon/QMKY", None, None);
        let found = WikidataIds.lookup(&cx, &s).await.unwrap();
        assert_eq!(keys(&found), wanted, "{qids:?}");
    }
}

/// The western honey bee's GBIF key is on two items at their best rank: it names no one item,
/// so the link takes no key and joins nothing.
#[tokio::test]
async fn an_id_two_items_carry_joins_nothing() {
    let recorded = Recorded::new();
    let cx = cx(recorded.clone(), Config::default());
    let s = subject("https://www.gbif.org/species/1341976", None, None);
    assert!(WikidataIds.applies(&s));
    let found = WikidataIds.lookup(&cx, &s).await.unwrap();
    assert!(found.keys.is_empty(), "{:?}", found.keys);
    // Both items were read and verified, not merely searched.
    let read = recorded
        .seen()
        .into_iter()
        .filter(|u| u.contains("action=wbgetentities"))
        .collect::<Vec<_>>()
        .join(" ");
    for qid in ["Q30034", "Q142207773"] {
        assert!(read.contains(qid), "{qid}: {read}");
    }
}

/// An item over its read's cap can't be verified: the link takes no key, and the run does not
/// fail (it would retry and read the same megabytes again).
#[tokio::test]
async fn an_item_over_its_cap_joins_nothing_and_fails_nothing() {
    let cx = cx(
        Recorded::with_too_large(&["action=wbgetentities"]),
        Config::default(),
    );
    let s = subject("https://www.gbif.org/species/5219404", None, None);
    let found = WikidataIds.lookup(&cx, &s).await.unwrap();
    assert!(found.keys.is_empty(), "{:?}", found.keys);
}

/// A link its own service's record already keyed to an item (`own_ids`) is left to that source;
/// its own earlier key does not stop it.
#[test]
fn a_link_another_source_keyed_is_left_to_it() {
    let mut s = subject("https://www.gbif.org/species/5219404", None, None);
    s.keys = vec![("wikidata:Q140".into(), "wikidata_ids".into())];
    assert!(WikidataIds.applies(&s));
    s.keys = vec![("wikidata:Q140".into(), "own_ids".into())];
    assert!(!WikidataIds.applies(&s));
    // Other sources never start from its key.
    s.keys = vec![("wikidata:Q140".into(), "wikidata_ids".into())];
    assert_eq!(s.start_keys_in("wikidata").count(), 0);
    assert_eq!(s.keys_in("wikidata").collect::<Vec<_>>(), ["Q140"]);
}

/// A YouTube handle (P11245) names its channel's item; a link no item carries finds nothing and
/// asks no more than its search.
#[tokio::test]
async fn a_handle_names_its_item_and_an_unknown_one_nothing() {
    let recorded = Recorded::new();
    let cx = cx(recorded.clone(), Config::default());
    let found = WikidataIds
        .lookup(
            &cx,
            &subject("https://www.youtube.com/@veritasium", None, None),
        )
        .await
        .unwrap();
    assert_eq!(keys(&found), ["wikidata:Q7921397"]);
    let before = recorded.seen().len();
    let found = WikidataIds
        .lookup(
            &cx,
            &subject("https://www.gbif.org/species/999999999", None, None),
        )
        .await
        .unwrap();
    assert!(found.keys.is_empty());
    assert_eq!(recorded.seen().len(), before + 1, "{:?}", recorded.seen());
}

/// Links another source keys by its own rules, Wikidata's own item links and pages no formatter
/// URL makes are not this source's.
#[test]
fn other_sources_links_are_left_to_them() {
    for uri in [
        "https://www.wikidata.org/wiki/Q140",
        "https://en.wikipedia.org/wiki/Lion",
        "https://www.imdb.com/title/tt0111161/",
        "https://openalex.org/W2741809807",
        "https://musicbrainz.org/artist/5b11f4ce-a62d-471e-81fc-a69a8278c7da",
        "https://www.openstreetmap.org/node/1504546320",
        "https://www.gbif.org/what-is-gbif",
        "https://www.gbif.org/species/5219404?locale=de",
        "https://doi.org/10.1101/2020.01.01.000001",
        "https://example.com/x",
    ] {
        assert!(!WikidataIds.applies(&subject(uri, None, None)), "{uri}");
    }
}
