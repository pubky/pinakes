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

/// A GBIF species page and its root both read as the lion's GBIF taxon key (P846), carried by
/// Q140 alone: the link's key is `wikidata:Q140`, the key of the lion's Wikipedia articles and
/// Wikidata item. No link, fact or image of its own: the link stays its own card.
#[tokio::test]
async fn a_gbif_species_joins_its_wikidata_item() {
    for uri in [
        "https://www.gbif.org/species/5219404",
        "https://gbif.org/species/5219404/",
        "gbif:species/5219404",
    ] {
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

/// The western honey bee's GBIF key is on two items at their best rank: it names no one item,
/// so the link takes no key and joins nothing.
#[tokio::test]
async fn an_id_two_items_carry_joins_nothing() {
    let cx = cx(Recorded::new(), Config::default());
    let s = subject("https://www.gbif.org/species/1341976", None, None);
    assert!(WikidataIds.applies(&s));
    let found = WikidataIds.lookup(&cx, &s).await.unwrap();
    assert!(found.keys.is_empty(), "{:?}", found.keys);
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
        "https://example.com/x",
    ] {
        assert!(!WikidataIds.applies(&subject(uri, None, None)), "{uri}");
    }
}
