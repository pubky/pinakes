//! Catalogue cards in search: found by text, label, type and place; a catalogue switched off
//! leaves search at once and the index at its next pass; `referenced=true` keeps referenced
//! units only; fame and activity weigh as the ranking says; labels and tags stay apart; a card
//! whose link someone referenced is listed once, as the resource; an update run's changes reach
//! the index through its queue.
use pinakes_core::{
    api::{self, AppState},
    catalogue::{store, Card, Catalogue},
    config::Config,
    model::{Point, ResourceMeta},
    search_index,
};
use serde_json::Value;
use sqlx::PgPool;
mod common;
use common::author;

/// A Wikidata card.
fn card(
    n: usize,
    name: &str,
    type_name: &str,
    labels: &[&str],
    point: Option<(f64, f64)>,
    fame: f32,
) -> Card {
    Card {
        source_id: format!("Q{n}"),
        uri: format!("https://en.wikipedia.org/wiki/Item_{n}"),
        r#type: type_name.into(),
        name: name.into(),
        description: Some(format!("{name}, an item.")),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        keys: vec![format!("wikidata:Q{n}")],
        point: point.map(|(lat, lon)| Point { lat, lon }),
        fame,
        ..Card::default()
    }
}
/// `cards` written by a full import of `catalogue` that has finished.
async fn import(pool: &PgPool, catalogue: Catalogue, cards: &[Card]) {
    store::upsert(pool, catalogue, 1, cards, None)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET generation=1,last_import_at=now() WHERE catalogue=$1")
        .bind(catalogue.name())
        .execute(pool)
        .await
        .unwrap();
}
/// A referenced link named `name`, tagged `label` by `taggers` authors.
async fn referenced(pool: &PgPool, uri: &str, name: &str, label: &str, taggers: usize) -> String {
    let id = pinakes_core::store::ensure_resource(pool, uri)
        .await
        .unwrap();
    let mut doc = ResourceMeta::new(uri, "web", 86400);
    doc.name = Some(name.into());
    doc.description = Some("A page.".into());
    doc.set_type("WebPage");
    pinakes_core::store::save_document(pool, &id, 0, &doc)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) SELECT $1,'bot'||$2||'-'||g,'tag',$3,'/pub/app/tags/'||$2||'-'||g,now() FROM generate_series(1,$4) g")
        .bind(&id)
        .bind(uri)
        .bind(label)
        .bind(taggers as i32)
        .execute(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    pinakes_core::store::recompute_scores(&mut tx, std::slice::from_ref(&id))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    id
}
fn app(pool: &PgPool, config: Config) -> axum::Router {
    api::router(AppState::new(pool.clone(), config).unwrap())
}
fn items(page: &Value) -> Vec<Value> {
    page["items"].as_array().unwrap().clone()
}
fn names(page: &Value) -> Vec<String> {
    items(page)
        .iter()
        .map(|i| i["name"].as_str().unwrap_or_default().to_owned())
        .collect()
}
/// Passes (at most three) until the index files no longer hold `word`: a merge after a removal
/// that a merge of Tantivy's own raced is owed to a later pass.
async fn merged_out(index: &search_index::SearchIndex, pool: &PgPool, word: &str) -> bool {
    for _ in 0..3 {
        index.settle();
        if !index.holds_word(word) {
            return true;
        }
        index.sync(pool).await.unwrap();
    }
    index.settle();
    !index.holds_word(word)
}
fn unit(n: usize) -> String {
    search_index::card_unit(&format!("https://en.wikipedia.org/wiki/Item_{n}")).unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn catalogue_cards_are_found_by_text_label_type_and_place(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[
            card(
                1,
                "Matterhorn",
                "Mountain",
                &["alps", "mountain"],
                Some((45.9763, 7.6586)),
                0.9,
            ),
            card(
                2,
                "Aletsch Glacier",
                "Landform",
                &["alps"],
                Some((46.4422, 8.0703)),
                0.6,
            ),
            card(3, "Kind of Blue", "MusicAlbum", &["jazz"], None, 0.8),
        ],
    )
    .await;
    let app = app(&pool, Config::default());
    // By text: the card as the app reads it.
    let page = common::get(&app, "/v1/search?q=matterhorn").await;
    let first = &items(&page)[0];
    assert_eq!(first["id"], unit(1).as_str());
    assert_eq!(first["uri"], "https://en.wikipedia.org/wiki/Item_1");
    assert_eq!(first["name"], "Matterhorn");
    assert_eq!(first["type"], "Mountain");
    assert_eq!(first["status"], "ok");
    assert_eq!(first["labels"], serde_json::json!(["alps", "mountain"]));
    assert_eq!(first["refs"], serde_json::json!([]));
    assert_eq!(first["collections"], 0);
    assert!(first["point"].is_object());
    // A typo, a word start, folded letters.
    for q in ["matterhrn", "matter", "MATTERHORN"] {
        assert_eq!(
            names(&common::get(&app, &format!("/v1/search?q={q}")).await)[0],
            "Matterhorn",
            "{q}"
        );
    }
    // By label (as `tags`), by type (with its subtypes), near a point, without text.
    assert_eq!(
        names(&common::get(&app, "/v1/search?tags=alps").await),
        ["Matterhorn", "Aletsch Glacier"],
        "best known first"
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?tags=alps,jazz&match=all").await),
        Vec::<String>::new()
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?type=Mountain").await),
        ["Matterhorn"]
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?type=Place").await),
        ["Matterhorn", "Aletsch Glacier"]
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?exclude_type=Place").await),
        ["Kind of Blue"]
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?near=45.97,7.65&radius=5000").await),
        ["Matterhorn"]
    );
    assert_eq!(
        names(
            &common::get(
                &app,
                "/v1/search?q=alps&tags=alps&near=46.44,8.07&radius=5000"
            )
            .await
        ),
        Vec::<String>::new(),
        "a label never matches text alone"
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=glacier&near=46.44,8.07&radius=5000").await),
        ["Aletsch Glacier"]
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?near=46.2,7.8&radius=60000&sort=distance").await),
        ["Matterhorn", "Aletsch Glacier"]
    );
    // Facets count the labels.
    let facets = common::get(&app, "/v1/search?tags=alps&facet=tags,type").await["facets"].clone();
    assert_eq!(
        facets["tags"][0],
        serde_json::json!({"label": "alps", "count": 2})
    );
    assert_eq!(facets["type"].as_array().unwrap().len(), 2);
    // `sort=recent` with text includes unreferenced catalogue cards.
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=matterhorn&sort=recent").await),
        ["Matterhorn"]
    );
    // Searches about references or starts never list a card nobody referenced.
    for path in [
        "/v1/search?q=matterhorn&referenced=true",
        "/v1/search?tags=alps&referenced=true",
        "/v1/search?q=matterhorn&sort=recent&referenced=true",
        "/v1/search?sort=trending",
        "/v1/search?sort=start",
        &format!("/v1/search?q=matterhorn&author={}", author(1)),
    ] {
        assert!(items(&common::get(&app, path).await).is_empty(), "{path}");
    }
}

/// A catalogue switched off leaves every search at once, though the index still holds its cards;
/// the index's next pass removes them.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalogue_switched_off_leaves_search_at_once(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Matterhorn", "Mountain", &["alps"], None, 0.9)],
    )
    .await;
    import(
        &pool,
        Catalogue::Musicbrainz,
        &[Card {
            source_id: "a".into(),
            uri: "https://musicbrainz.org/artist/0383dadf-2a4e-4d10-a46a-e9e041da8eb3".into(),
            r#type: "MusicGroup".into(),
            name: "Cervino Quartet".into(),
            labels: vec!["jazz".into()],
            ..Card::default()
        }],
    )
    .await;
    let on = AppState::new(pool.clone(), Config::default()).unwrap();
    let index = on.search_index.clone();
    let on = api::router(on);
    assert_eq!(
        names(&common::get(&on, "/v1/search?q=matterhorn").await),
        ["Matterhorn"]
    );
    index.settle();
    assert!(index.holds_word("matterhorn"));
    let mut config = Config::default();
    config.catalogues.wikidata.enabled = false;
    let mut off = AppState::new(pool.clone(), config.clone()).unwrap();
    off.search_index = index.clone();
    let off = api::router(off);
    // At once: the index still holds the card.
    assert!(items(&common::get(&off, "/v1/search?q=matterhorn").await).is_empty());
    assert_eq!(
        names(&common::get(&off, "/v1/search?q=cervino").await),
        ["Cervino Quartet"]
    );
    assert_eq!(
        names(&common::get(&off, "/v1/search?tags=alps").await),
        Vec::<String>::new()
    );
    assert_eq!(
        names(&common::get(&off, "/v1/search?type=Mountain").await),
        Vec::<String>::new()
    );
    // The next pass of an index for this configuration removes its documents.
    index.set_catalogues(&config.catalogues.enabled_names());
    index.sync(&pool).await.unwrap();
    assert!(merged_out(&index, &pool, "matterhorn").await);
    assert!(index.holds_word("cervino"));
    // Every catalogue off: none listed, and the index holds none.
    config.catalogues.enabled = false;
    let none = app(&pool, config.clone());
    assert!(items(&common::get(&none, "/v1/search?q=cervino").await).is_empty());
    index.set_catalogues(&config.catalogues.enabled_names());
    index.sync(&pool).await.unwrap();
    assert!(merged_out(&index, &pool, "cervino").await);
}

/// Fame and activity: a famous card the text names exactly comes before a link a thousand
/// accounts tagged; of a tagged link and a card the text matches equally, the tagged link first.
#[sqlx::test(migrations = "../../migrations")]
async fn fame_and_tags_rank_as_the_ranking_says(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[
            card(1, "Aurora", "Thing", &[], None, 1.0),
            card(2, "Comet", "Thing", &[], None, 0.0),
        ],
    )
    .await;
    referenced(
        &pool,
        "https://example.org/aurora-timelapse",
        "Aurora borealis timelapse",
        "sky",
        1000,
    )
    .await;
    referenced(&pool, "https://example.org/comet", "Comet", "space", 5).await;
    let app = app(&pool, Config::default());
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=aurora").await),
        ["Aurora", "Aurora borealis timelapse"]
    );
    let page = common::get(&app, "/v1/search?q=comet").await;
    assert_eq!(items(&page)[0]["uri"], "https://example.org/comet");
    assert_eq!(
        items(&page)[1]["uri"],
        "https://en.wikipedia.org/wiki/Item_2"
    );
    // Without text: referenced first, then the cards, best known first.
    assert_eq!(
        names(&common::get(&app, "/v1/search?limit=10").await),
        ["Aurora borealis timelapse", "Comet", "Aurora", "Comet"]
    );
}

/// Labels and tags stay apart: a card's labels in `labels`, people's tags on the link (Nexus); a
/// tag filter and the tags facet take both.
#[sqlx::test(migrations = "../../migrations")]
async fn labels_and_tags_stay_apart(pool: PgPool) {
    import(
        &pool,
        Catalogue::Musicbrainz,
        &[Card {
            source_id: "rg".into(),
            uri: "https://musicbrainz.org/release-group/8e8a594f-2175-37b0-b3a6-0d6c3b2a6a8a"
                .into(),
            r#type: "MusicAlbum".into(),
            name: "Kind of Blue".into(),
            labels: vec!["jazz".into(), "modal-jazz".into()],
            fame: 0.9,
            ..Card::default()
        }],
    )
    .await;
    let link = referenced(
        &pool,
        "https://example.org/blue-train",
        "Blue Train",
        "jazz",
        3,
    )
    .await;
    let app = app(&pool, Config::default());
    let page = common::get(&app, "/v1/search?tags=jazz&facet=tags").await;
    let rows = items(&page);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], link.as_str());
    assert_eq!(rows[0]["labels"], serde_json::json!([]));
    assert!(!rows[0]["refs"].as_array().unwrap().is_empty());
    assert_eq!(rows[1]["labels"], serde_json::json!(["jazz", "modal-jazz"]));
    assert_eq!(rows[1]["refs"], serde_json::json!([]));
    assert_eq!(
        page["facets"]["tags"],
        serde_json::json!([{"label": "jazz", "count": 2}, {"label": "modal-jazz", "count": 1}])
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?tags=modal-jazz").await),
        ["Kind of Blue"]
    );
    // A resource read has no labels; the card is not a resource yet.
    let read = common::get(&app, &format!("/v1/resources/{link}")).await;
    assert!(read.get("labels").is_none());
}

/// A MusicBrainz catalogue card's labels are its genres there, MusicBrainz's supplementary
/// data: a search row that shows them credits MusicBrainz, from the entity's page. A MusicBrainz
/// card without labels, and another catalogue's labels (Wikidata's), carry no credit.
#[sqlx::test(migrations = "../../migrations")]
async fn a_musicbrainz_card_s_labels_carry_their_credit(pool: PgPool) {
    let album = |source_id: &str, name: &str, labels: &[&str]| Card {
        source_id: source_id.into(),
        uri: format!("https://musicbrainz.org/{source_id}"),
        r#type: "MusicAlbum".into(),
        name: name.into(),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        fame: 0.9,
        ..Card::default()
    };
    import(
        &pool,
        Catalogue::Musicbrainz,
        &[
            album(
                "release-group/8e8a594f-2175-37b0-b3a6-0d6c3b2a6a8a",
                "Kind of Blue",
                &["jazz", "modal-jazz"],
            ),
            album(
                "release-group/00000000-0000-4000-8000-000000000066",
                "Kind of Quiet",
                &[],
            ),
        ],
    )
    .await;
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(
            1,
            "Kind of Wikidata",
            "MusicAlbum",
            &["jazz"],
            None,
            0.1,
        )],
    )
    .await;
    let app = app(&pool, Config::default());
    let page = common::get(&app, "/v1/search?q=kind&limit=10").await;
    let rows = items(&page);
    let row = |name: &str| {
        rows.iter()
            .find(|r| r["name"] == name)
            .unwrap_or_else(|| panic!("{name} in {page}"))
            .clone()
    };
    assert_eq!(
        row("Kind of Blue")["credits"],
        serde_json::json!([{
            "field": "labels", "provider": "musicbrainz",
            "source_url": "https://musicbrainz.org/release-group/8e8a594f-2175-37b0-b3a6-0d6c3b2a6a8a",
            "author": "MusicBrainz contributors", "license": "CC-BY-NC-SA-3.0",
            "license_url": "https://creativecommons.org/licenses/by-nc-sa/3.0/",
            "lang": null, "excerpted": false, "modified": false, "subject": null
        }])
    );
    assert_eq!(
        row("Kind of Blue")["labels"],
        serde_json::json!(["jazz", "modal-jazz"])
    );
    assert_eq!(row("Kind of Quiet")["credits"], serde_json::json!([]));
    assert_eq!(row("Kind of Wikidata")["credits"], serde_json::json!([]));
    assert_eq!(
        row("Kind of Wikidata")["labels"],
        serde_json::json!(["jazz"])
    );
}

/// A card built from a MusicBrainz catalogue card credits its labels on a read; with the
/// MusicBrainz catalogue switched off it shows no labels, and no credit of them either.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalogue_switched_off_takes_its_labels_credit_along(pool: PgPool) {
    let uri = "https://musicbrainz.org/release-group/8e8a594f-2175-37b0-b3a6-0d6c3b2a6a8a";
    let id = pinakes_core::store::ensure_resource(&pool, uri)
        .await
        .unwrap();
    let mut doc = ResourceMeta::new(uri, pinakes_core::catalogue::join::SOURCE, 86400);
    doc.name = Some("Kind of Blue".into());
    doc.set_type("MusicAlbum");
    doc.labels = vec!["jazz".into(), "modal-jazz".into()];
    doc.catalogue = Some(pinakes_core::model::CatalogueRef {
        catalogue: "musicbrainz".into(),
        source_id: "release-group/8e8a594f-2175-37b0-b3a6-0d6c3b2a6a8a".into(),
        hash: "00".into(),
        summary: None,
    });
    pinakes_core::store::save_document(&pool, &id, 0, &doc)
        .await
        .unwrap();
    let read = |config: Config| {
        let app = app(&pool, config);
        let path = format!("/v1/resources/{id}");
        async move { common::get(&app, &path).await }
    };
    let on = read(Config::default()).await;
    assert_eq!(
        on["labels"],
        serde_json::json!(["jazz", "modal-jazz"]),
        "{on}"
    );
    let fields: Vec<&str> = on["credits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["field"].as_str().unwrap())
        .collect();
    assert_eq!(fields, ["labels"], "{on}");
    let mut config = Config::default();
    config.catalogues.musicbrainz.enabled = false;
    let off = read(config).await;
    assert!(off.get("labels").is_none(), "{off}");
    assert_eq!(off["credits"], serde_json::json!([]), "{off}");
}

/// A card whose link someone referenced is listed once: as the resource.
#[sqlx::test(migrations = "../../migrations")]
async fn a_referenced_card_is_listed_once(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Matterhorn", "Mountain", &["alps"], None, 0.9)],
    )
    .await;
    let id = referenced(
        &pool,
        "https://en.wikipedia.org/wiki/Item_1",
        "Matterhorn",
        "climbing",
        2,
    )
    .await;
    assert_eq!(id, unit(1));
    let app = app(&pool, Config::default());
    for path in [
        "/v1/search?q=matterhorn",
        "/v1/search?type=WebPage,Mountain",
        "/v1/search",
        "/v1/search?q=matterhorn&collapse=group",
        "/v1/search?type=WebPage,Mountain&collapse=group",
        "/v1/search?collapse=group",
    ] {
        let page = common::get(&app, path).await;
        assert_eq!(items(&page).len(), 1, "{path}: {page}");
        assert_eq!(items(&page)[0]["labels"], serde_json::json!([]), "{path}");
        assert_eq!(items(&page)[0]["name"], "Matterhorn", "{path}");
        assert_eq!(items(&page)[0]["type"], "WebPage", "{path}");
        // The facets count the unit as the page lists it: the resource's type and tags, not the
        // card's.
        let sep = if path.contains('?') { '&' } else { '?' };
        let page = common::get(&app, &format!("{path}{sep}facet=type,tags")).await;
        assert_eq!(
            page["facets"]["type"],
            serde_json::json!([{"type": "WebPage", "count": 1, "type_path": ["Thing", "CreativeWork", "WebPage"]}]),
            "{path}: {page}"
        );
        assert_eq!(
            page["facets"]["tags"],
            serde_json::json!([{"label": "climbing", "count": 1}]),
            "{path}: {page}"
        );
    }
}

/// An update run's changes reach the index through its queue, and so do a later full import's
/// (its new and removed cards too, so the catalogue is not read again); a first full import's
/// by the index reading the catalogue's cards again.
#[sqlx::test(migrations = "../../migrations")]
async fn an_update_run_and_a_later_import_change_the_index_through_its_queue(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Matterhorn", "Mountain", &[], None, 0.9)],
    )
    .await;
    let app = app(&pool, Config::default());
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=matterhorn").await),
        ["Matterhorn"]
    );
    sqlx::query("UPDATE catalogue_state SET run='update' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    store::upsert(
        &pool,
        Catalogue::Wikidata,
        1,
        &[
            card(1, "Monte Cervino", "Mountain", &[], None, 0.9),
            card(4, "Weisshorn", "Mountain", &[], None, 0.5),
        ],
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=cervino").await),
        ["Monte Cervino"]
    );
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=weisshorn").await),
        ["Weisshorn"]
    );
    assert!(items(&common::get(&app, "/v1/search?q=matterhorn").await).is_empty());
    store::remove(&pool, Catalogue::Wikidata, &["Q4".into()], None)
        .await
        .unwrap();
    assert!(items(&common::get(&app, "/v1/search?q=weisshorn").await).is_empty());
    let queued = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM search_index_catalogue_queue")
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let before = queued().await;
    assert!(before > 0, "an update run queues its cards");
    // A later full import (one has finished before) queues its new card and the card its end
    // removes, and each reaches the index while the import still runs.
    sqlx::query("UPDATE catalogue_state SET run='import',generation=2 WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    store::upsert(
        &pool,
        Catalogue::Wikidata,
        2,
        &[card(5, "Dom", "Mountain", &[], None, 0.4)],
        None,
    )
    .await
    .unwrap();
    assert_eq!(queued().await, before + 1);
    assert_eq!(names(&common::get(&app, "/v1/search?q=dom").await), ["Dom"]);
    store::finish_import(&pool, Catalogue::Wikidata, 2)
        .await
        .unwrap();
    assert!(items(&common::get(&app, "/v1/search?q=cervino").await).is_empty());
    let later = queued().await;
    // A first full import queues nothing: its cards are found once it has finished.
    sqlx::query("INSERT INTO catalogue_state(catalogue,run,phase,generation) VALUES('musicbrainz','import','import',1)")
        .execute(&pool)
        .await
        .unwrap();
    let mut song = card(9, "Hörnli Song", "MusicRecording", &[], None, 0.4);
    song.source_id = "recording/1".into();
    store::upsert(&pool, Catalogue::Musicbrainz, 1, &[song], None)
        .await
        .unwrap();
    assert_eq!(queued().await, later);
    sqlx::query(
        "UPDATE catalogue_state SET run=NULL,last_import_at=now() WHERE catalogue='musicbrainz'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=hornli").await),
        ["Hörnli Song"]
    );
    assert_eq!(queued().await, later, "read again, not queued");
}

/// A catalogue read again after its first full import, a part per pass: the queues are drained
/// before each part, so a new tag is found while the re-read is under way; a card changed in place
/// during the import is found by its new name before the import ends; at the end the cards gone
/// since leave.
#[sqlx::test(migrations = "../../migrations")]
async fn a_reread_goes_a_part_per_pass(pool: PgPool) {
    // The catalogue's first full import is under way (none has finished): the index reads the
    // cards there are when it is built.
    let cards: Vec<Card> = (1..=6)
        .map(|n| card(n, &format!("Peak {n}"), "Mountain", &[], None, 0.5))
        .collect();
    store::upsert(&pool, Catalogue::Wikidata, 1, &cards, None)
        .await
        .unwrap();
    let index = search_index::SearchIndex::in_memory_with_reread_part(2);
    index.set_catalogues(&["wikidata"]);
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    assert_eq!(
        items(&common::get(&app, "/v1/search?q=peak").await).len(),
        6
    );
    // The import goes on: a card renamed in place, one added, one gone at its end.
    sqlx::query("UPDATE catalogue_state SET run='import',generation=2 WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    let mut next: Vec<Card> = (1..=5)
        .map(|n| card(n, &format!("Peak {n}"), "Mountain", &[], None, 0.5))
        .collect();
    next[0].name = "Summit One".into();
    next[0].description = Some("Renamed.".into());
    next.push(card(7, "Peak 7", "Mountain", &[], None, 0.5));
    store::upsert(&pool, Catalogue::Wikidata, 2, &next, None)
        .await
        .unwrap();
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=summit").await),
        ["Summit One"]
    );
    let key = |source_id: &'static str| {
        let pool = pool.clone();
        async move {
            let id: i64 = sqlx::query_scalar("SELECT id FROM catalogue_card WHERE source_id=$1")
                .bind(source_id)
                .fetch_one(&pool)
                .await
                .unwrap();
            format!("catalogue:{id}")
        }
    };
    let (gone, added) = (key("Q6").await, key("Q7").await);
    let kept = [key("Q1").await, key("Q2").await, key("Q5").await];
    store::finish_import(&pool, Catalogue::Wikidata, 2)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET run=NULL,last_import_at=now()+interval '1 second' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    // The first pass after the import: one part (two cards); the new card is not read yet, and a
    // tag written meanwhile is found.
    let link = referenced(
        &pool,
        "https://example.org/peak-guide",
        "Peak guide",
        "hiking",
        1,
    )
    .await;
    let page = names(&common::get(&app, "/v1/search?q=peak&limit=20").await);
    assert!(page.contains(&"Peak guide".to_owned()), "{page:?}");
    assert!(!page.contains(&"Peak 7".to_owned()), "{page:?}");
    // The index itself, not only the page: the new card has no document yet, the gone one keeps
    // its document until the last part.
    let held = index.documents();
    assert!(held.contains(&link), "{held:?}");
    assert!(!held.contains(&added) && held.contains(&gone), "{held:?}");
    assert!(kept.iter().all(|k| held.contains(k)), "{held:?}");
    // The passes after: every part, then the gone card leaves.
    for _ in 0..4 {
        common::get(&app, "/v1/search?q=peak").await;
    }
    let mut page = names(&common::get(&app, "/v1/search?q=peak&limit=20").await);
    page.sort();
    assert_eq!(
        page,
        [
            "Peak 2",
            "Peak 3",
            "Peak 4",
            "Peak 5",
            "Peak 7",
            "Peak guide"
        ]
    );
    let held = index.documents();
    assert!(held.contains(&added) && !held.contains(&gone), "{held:?}");
    assert_eq!(held.len(), 7, "six cards and the link: {held:?}");
}

/// The catalogue queue is read a batch per pass: an update run that writes faster than the index
/// reads holds back neither the resource queue nor a re-read.
#[sqlx::test(migrations = "../../migrations")]
async fn the_catalogue_queue_is_read_a_batch_per_pass(pool: PgPool) {
    let cards: Vec<Card> = (1..=5)
        .map(|n| card(n, &format!("Peak {n}"), "Mountain", &[], None, 0.5))
        .collect();
    import(&pool, Catalogue::Wikidata, &cards).await;
    let index = search_index::SearchIndex::in_memory_with_batch(2);
    index.set_catalogues(&["wikidata"]);
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    assert_eq!(
        items(&common::get(&app, "/v1/search?q=peak").await).len(),
        5
    );
    sqlx::query("UPDATE catalogue_state SET run='update' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    let renamed: Vec<Card> = (1..=5)
        .map(|n| card(n, &format!("Summit {n}"), "Mountain", &[], None, 0.5))
        .collect();
    store::upsert(&pool, Catalogue::Wikidata, 1, &renamed, None)
        .await
        .unwrap();
    // Each pass (one before each search here) reads two of the five changes.
    for found in [2, 4, 5] {
        assert_eq!(
            items(&common::get(&app, "/v1/search?q=summit&limit=20").await).len(),
            found
        );
    }
}

/// A catalogue switched off during its first re-read (documents written, no import recorded
/// yet) leaves the index files at the next pass.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalogue_switched_off_during_its_reread_leaves_the_index(pool: PgPool) {
    let cards: Vec<Card> = (1..=6)
        .map(|n| card(n, &format!("Peak {n}"), "Mountain", &[], None, 0.5))
        .collect();
    import(&pool, Catalogue::Wikidata, &cards).await;
    let index = search_index::SearchIndex::in_memory_with_reread_part(2);
    index.set_catalogues(&[]);
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    common::get(&app, "/v1/search?q=peak").await;
    index.settle();
    assert!(!index.holds_word("peak"));
    // Switched on: the first part of its re-read.
    index.set_catalogues(&["wikidata"]);
    common::get(&app, "/v1/search?q=peak").await;
    index.settle();
    assert!(index.holds_word("peak"));
    // Switched off before the re-read ends.
    index.set_catalogues(&[]);
    common::get(&app, "/v1/search?q=peak").await;
    assert!(merged_out(&index, &pool, "peak").await);
}

/// A card whose link a resource has that search does not list (a link referenced but not read
/// yet) is still found as the card.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_behind_a_pending_link_is_found(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Matterhorn", "Mountain", &["alps"], None, 0.9)],
    )
    .await;
    let id = pinakes_core::store::ensure_resource(&pool, "https://en.wikipedia.org/wiki/Item_1")
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag','alps','/pub/app/tags/x',now())")
        .bind(&id)
        .bind(author(1))
        .execute(&pool)
        .await
        .unwrap();
    let app = app(&pool, Config::default());
    let page = common::get(&app, "/v1/search?q=matterhorn").await;
    assert_eq!(names(&page), ["Matterhorn"]);
    assert_eq!(items(&page)[0]["labels"], serde_json::json!(["alps"]));
}

/// Nearest first by the distance on the globe, also when the candidates are cut: far north, a
/// card a few degrees of longitude away is nearer than fifty a degree of latitude away.
#[sqlx::test(migrations = "../../migrations")]
async fn nearest_first_is_the_distance_on_the_globe(pool: PgPool) {
    let mut cards: Vec<Card> = (1..=50)
        .map(|n| {
            card(
                n,
                &format!("North {n}"),
                "Place",
                &[],
                Some((80.9, 5.0 + n as f64 / 1000.0)),
                0.5,
            )
        })
        .collect();
    cards.push(card(99, "East", "Place", &[], Some((80.0, 10.0)), 0.5));
    import(&pool, Catalogue::Wikidata, &cards).await;
    let mut config = Config::default();
    config.search.text_candidates = 50;
    let app = app(&pool, config);
    let page = common::get(&app, "/v1/search?near=80.0,5.0&radius=200000&sort=distance").await;
    assert_eq!(names(&page)[0], "East");
}

/// Without text, a card nobody referenced comes after every referenced link, even a card of fame 1
/// and a link whose activity is 0 (its score not counted yet).
#[sqlx::test(migrations = "../../migrations")]
async fn a_famous_card_comes_after_an_inactive_link(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Matterhorn", "Mountain", &["alps"], None, 1.0)],
    )
    .await;
    let id = referenced(&pool, "https://example.org/old", "Old page", "alps", 1).await;
    sqlx::query("DELETE FROM resource_score WHERE resource_id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let app = app(&pool, Config::default());
    // Either order of the two IDs: the link first.
    assert_eq!(
        names(&common::get(&app, "/v1/search?tags=alps").await),
        ["Old page", "Matterhorn"]
    );
}

/// `n_cards` synthetic Wikidata cards, each named with `round`: a round changes every card.
fn bench_cards(n_cards: usize, round: usize) -> Vec<Card> {
    (0..n_cards)
        .map(|n| Card {
            source_id: format!("Q{n}"),
            uri: format!("https://en.wikipedia.org/wiki/Bench_{n}"),
            r#type: if n % 3 == 0 { "Place" } else { "Person" }.into(),
            name: format!("Bench item {n} round {round}"),
            description: Some(format!("A synthetic card number {n} for the benchmark.")),
            labels: vec![format!("label-{}", n % 50)],
            point: (n % 3 == 0).then(|| Point {
                lat: 45.0 + (n % 1000) as f64 / 1000.0,
                lon: 7.0 + (n % 777) as f64 / 777.0,
            }),
            fame: (n % 100) as f32 / 100.0,
            ..Card::default()
        })
        .collect()
}
/// The rows of the catalogue queue.
async fn catalogue_queued(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM search_index_catalogue_queue")
        .fetch_one(pool)
        .await
        .unwrap()
}
/// `index`, on disk, built by the daemon's task, which then stops.
async fn opened_on_disk(index: &std::sync::Arc<search_index::SearchIndex>, pool: &PgPool) {
    let passed = prometheus::IntGauge::new("passed", "test").unwrap();
    let opened = prometheus::IntGauge::new("opened", "test").unwrap();
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(index.clone().run(
        pool.clone(),
        std::time::Duration::from_millis(500),
        passed,
        opened.clone(),
        shutdown,
    ));
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        while opened.get() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the index opens");
    stop.send(true).unwrap();
    task.await.unwrap();
}
/// A full import of Wikidata that writes `cards` (no queue rows) and finishes; the time of the
/// write.
async fn bench_import(pool: &PgPool, cards: &[Card]) -> std::time::Duration {
    sqlx::query("INSERT INTO catalogue_state(catalogue,run,phase,generation) VALUES('wikidata','import','import',1)")
        .execute(pool)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    store::upsert(pool, Catalogue::Wikidata, 1, cards, None)
        .await
        .unwrap();
    let write = started.elapsed();
    sqlx::query("UPDATE catalogue_state SET run=NULL,phase='idle',last_import_at=now() WHERE catalogue='wikidata'")
        .execute(pool)
        .await
        .unwrap();
    write
}
/// An update run of Wikidata that writes `cards` (queued); the time of the write.
async fn bench_update(pool: &PgPool, cards: &[Card]) -> std::time::Duration {
    sqlx::query(
        "UPDATE catalogue_state SET run='update',phase='update' WHERE catalogue='wikidata'",
    )
    .execute(pool)
    .await
    .unwrap();
    let started = std::time::Instant::now();
    store::upsert(pool, Catalogue::Wikidata, 1, cards, None)
        .await
        .unwrap();
    started.elapsed()
}

/// The daemon's pass on disk reads an update run's changes from the catalogue queue a batch per
/// pass and deletes the rows it read: the queue ends empty and every card is found by its new
/// name.
#[sqlx::test(migrations = "../../migrations")]
async fn the_daemon_drains_the_catalogue_queue_on_disk(pool: PgPool) {
    let n_cards = 300;
    let root = common::unique_dir("index-catalogue-drain");
    let dir = root.join("index");
    let index = search_index::SearchIndex::on_disk_with_batch(&dir, 100);
    index.set_catalogues(&["wikidata"]);
    opened_on_disk(&index, &pool).await;
    bench_import(&pool, &bench_cards(n_cards, 1)).await;
    assert_eq!(catalogue_queued(&pool).await, 0);
    // The re-read (one part), and one pass more.
    for _ in 0..2 {
        index.sync(&pool).await.unwrap();
    }
    assert_eq!(index.documents().len(), n_cards, "every card read");
    bench_update(&pool, &bench_cards(n_cards, 2)).await;
    assert_eq!(catalogue_queued(&pool).await, n_cards as i64);
    // A hundred rows a pass: three passes.
    for pass in 1..=3 {
        index.sync(&pool).await.unwrap();
        assert_eq!(catalogue_queued(&pool).await, (n_cards - 100 * pass) as i64);
    }
    assert_eq!(
        catalogue_queued(&pool).await,
        0,
        "the rows read are deleted"
    );
    for n in [0, n_cards / 2, n_cards - 1] {
        let card: i64 = sqlx::query_scalar("SELECT id FROM catalogue_card WHERE source_id=$1")
            .bind(format!("Q{n}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let found = index
            .candidates(
                &pool,
                search_index::TextQuery {
                    text: format!("bench item {n} round 2"),
                    at: chrono::Utc::now(),
                    catalogues: vec!["wikidata".into()],
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap()
            .unwrap();
        let cards: Vec<Option<i64>> = found.units.iter().map(|u| u.card).collect();
        assert_eq!(cards, [Some(card)], "card {n}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// An update run that writes new cards between two passes of the daemon on disk: each pass
/// deletes only the queue rows it read, so the cards written meanwhile are read by the passes
/// after it, and the queue ends empty with every card found by its name.
#[sqlx::test(migrations = "../../migrations")]
async fn cards_written_between_two_passes_on_disk_are_read_by_the_next(pool: PgPool) {
    let root = common::unique_dir("index-catalogue-between");
    let dir = root.join("index");
    let index = search_index::SearchIndex::on_disk_with_batch(&dir, 100);
    index.set_catalogues(&["wikidata"]);
    opened_on_disk(&index, &pool).await;
    bench_import(&pool, &bench_cards(300, 1)).await;
    for _ in 0..2 {
        index.sync(&pool).await.unwrap();
    }
    assert_eq!(index.documents().len(), 300, "every card read");
    bench_update(&pool, &bench_cards(300, 2)).await;
    index.sync(&pool).await.unwrap();
    assert_eq!(catalogue_queued(&pool).await, 200);
    // The importer goes on: a hundred new cards, queued behind the rows the passes have not read.
    let new = bench_cards(400, 2).split_off(300);
    store::upsert(&pool, Catalogue::Wikidata, 1, &new, None)
        .await
        .unwrap();
    assert_eq!(catalogue_queued(&pool).await, 300);
    for _ in 0..3 {
        index.sync(&pool).await.unwrap();
    }
    assert_eq!(catalogue_queued(&pool).await, 0);
    assert_eq!(index.documents().len(), 400, "the new cards are read");
    for n in [0, 299, 300, 399] {
        let card: i64 = sqlx::query_scalar("SELECT id FROM catalogue_card WHERE source_id=$1")
            .bind(format!("Q{n}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let found = index
            .candidates(
                &pool,
                search_index::TextQuery {
                    text: format!("bench item {n} round 2"),
                    at: chrono::Utc::now(),
                    catalogues: vec!["wikidata".into()],
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap()
            .unwrap();
        let cards: Vec<Option<i64>> = found.units.iter().map(|u| u.card).collect();
        assert_eq!(cards, [Some(card)], "card {n}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A pass on disk deletes the queue rows it read and no others: a row an importer's transaction
/// wrote before the pass read the queue, committed only once the pass had read it (here while
/// the pass waits to read the cards), stays for the next pass. (Deleting up to the last row it
/// read, the pass took that earlier row unread.)
#[sqlx::test(migrations = "../../migrations")]
async fn a_queue_row_committed_during_a_pass_on_disk_is_left_for_the_next(pool: PgPool) {
    let root = common::unique_dir("index-catalogue-late");
    let dir = root.join("index");
    let index = search_index::SearchIndex::on_disk_with_batch(&dir, 1000);
    index.set_catalogues(&["wikidata"]);
    opened_on_disk(&index, &pool).await;
    bench_import(&pool, &bench_cards(20, 1)).await;
    for _ in 0..2 {
        index.sync(&pool).await.unwrap();
    }
    assert_eq!(index.documents().len(), 20, "every card read");
    bench_update(&pool, &bench_cards(10, 2)).await;
    // The importer's transaction queues a card (as a card's change does): its row comes before
    // the rows of the changes written next. It holds no lock on the cards.
    let q15: i64 = sqlx::query_scalar("SELECT id FROM catalogue_card WHERE source_id='Q15'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut late = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO search_index_catalogue_queue(card_id) VALUES($1)")
        .bind(q15)
        .execute(&mut *late)
        .await
        .unwrap();
    bench_update(&pool, &bench_cards(20, 2)[10..]).await;
    assert_eq!(catalogue_queued(&pool).await, 20);
    // The pass reads the queue's committed rows, then waits to read their cards.
    let mut locker = pool.begin().await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        sqlx::query("LOCK TABLE catalogue_card IN ACCESS EXCLUSIVE MODE").execute(&mut *locker),
    )
    .await
    .expect("nothing else holds the cards")
    .unwrap();
    let pass = {
        let (index, pool) = (index.clone(), pool.clone());
        tokio::spawn(async move { index.sync(&pool).await })
    };
    common::lock_waiters_reach(&pool, 1, "the pass").await;
    late.commit().await.unwrap();
    locker.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), pass)
        .await
        .expect("the pass ends")
        .unwrap()
        .unwrap();
    assert_eq!(catalogue_queued(&pool).await, 1, "the late row stays");
    index.sync(&pool).await.unwrap();
    assert_eq!(catalogue_queued(&pool).await, 0);
    for n in [0, 15, 19] {
        let card: i64 = sqlx::query_scalar("SELECT id FROM catalogue_card WHERE source_id=$1")
            .bind(format!("Q{n}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        let found = index
            .candidates(
                &pool,
                search_index::TextQuery {
                    text: format!("bench item {n} round 2"),
                    at: chrono::Utc::now(),
                    catalogues: vec!["wikidata".into()],
                    ..Default::default()
                },
                10,
            )
            .await
            .unwrap()
            .unwrap();
        let cards: Vec<Option<i64>> = found.units.iter().map(|u| u.card).collect();
        assert_eq!(cards, [Some(card)], "card {n}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The cost of catalogue cards in the index, for the handoff: 100,000 cards written by a full
/// import (no queue rows; the next pass reads them all), then 100,000 changed by an update run
/// (queued, drained a batch at a time). Run with `--ignored --nocapture`.
#[sqlx::test(migrations = "../../migrations")]
#[ignore]
async fn catalogue_index_cost_at_100k_cards(pool: PgPool) {
    // `PINAKES_BENCH_CARDS` cards (100 000 unless set), for a run at a catalogue's size.
    let n_cards: usize = std::env::var("PINAKES_BENCH_CARDS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(100_000);
    let queued = || catalogue_queued(&pool);
    let root = common::unique_dir("index-bench");
    let dir = root.join("index");
    let index = search_index::SearchIndex::on_disk(&dir);
    index.set_catalogues(&["wikidata"]);
    opened_on_disk(&index, &pool).await;
    // A full import: written, then finished.
    let write = bench_import(&pool, &bench_cards(n_cards, 1)).await;
    let after_import = queued().await;
    // The re-read goes a part (20,000 cards) per pass: as many passes as it takes, and one more.
    let started = std::time::Instant::now();
    let parts = n_cards.div_ceil(20_000) + 1;
    for _ in 0..parts {
        index.sync(&pool).await.unwrap();
    }
    let bulk = started.elapsed();
    assert_eq!(index.documents().len(), n_cards, "every card read");
    let size: u64 = walk(&dir);
    // An update run that changes every card.
    let update_write = bench_update(&pool, &bench_cards(n_cards, 2)).await;
    let after_update = queued().await;
    // One batch (20,000 rows) of the catalogue queue per pass.
    let started = std::time::Instant::now();
    let mut passes = 0;
    while queued().await > 0 {
        index.sync(&pool).await.unwrap();
        passes += 1;
    }
    let drain = started.elapsed();
    let left = queued().await;
    let found = index
        .candidates(
            &pool,
            search_index::TextQuery {
                text: "bench item 77777 round 2".into(),
                at: chrono::Utc::now(),
                catalogues: vec!["wikidata".into()],
                inside_words: true,
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap()
        .unwrap();
    println!(
        "bench: import write {write:?}, queue rows after the import {after_import}; bulk re-read {bulk:?} ({parts} passes), index {} MB ({} B per card); update write {update_write:?}, queue rows {after_update}; drain {drain:?} ({passes} passes), left {left}; first candidate {:?}",
        size / 1_000_000,
        size / n_cards as u64,
        found.units.first().map(|c| c.card)
    );
    assert_eq!(after_import, 0);
    assert_eq!(left, 0);
    // A link that loses its text while its document sits in one segment with every card (the
    // largest segment a merge after a removal may have to rewrite): the pass returns at once, a
    // commit and a search go on while the merge rewrites the segment in the background.
    let link = pinakes_core::store::ensure_resource(&pool, "https://example.org/bench-vanishing")
        .await
        .unwrap();
    let mut doc = ResourceMeta::new("https://example.org/bench-vanishing", "web", 86400);
    doc.name = Some("Bench vanishing zyzzyva".into());
    pinakes_core::store::save_document(&pool, &link, 0, &doc)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,'bench','tag','bench','/pub/app/tags/bench',now())")
        .bind(&link)
        .execute(&pool)
        .await
        .unwrap();
    index.sync(&pool).await.unwrap();
    let started = std::time::Instant::now();
    index.merge_all().unwrap();
    let one_segment = started.elapsed();
    let segments = index.segments();
    assert!(index.holds_word("zyzzyva"));
    sqlx::query("UPDATE resource SET name=NULL, doc=doc-'name'-'description' WHERE id=$1")
        .bind(&link)
        .execute(&pool)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    index.sync(&pool).await.unwrap();
    let lost_pass = started.elapsed();
    let other =
        pinakes_core::store::ensure_resource(&pool, "https://example.org/bench-during-merge")
            .await
            .unwrap();
    let mut doc = ResourceMeta::new("https://example.org/bench-during-merge", "web", 86400);
    doc.name = Some("Bench during merge".into());
    pinakes_core::store::save_document(&pool, &other, 0, &doc)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,'bench2','tag','bench','/pub/app/tags/bench2',now())")
        .bind(&other)
        .execute(&pool)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    index.sync(&pool).await.unwrap();
    let commit_during = started.elapsed();
    let started = std::time::Instant::now();
    let during = index
        .candidates(
            &pool,
            search_index::TextQuery {
                text: "bench during merge".into(),
                at: chrono::Utc::now(),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap()
        .unwrap();
    let search_during = started.elapsed();
    let started = std::time::Instant::now();
    index.settle();
    let merge_left = started.elapsed();
    let purged = index.purges();
    println!(
        "bench: {n_cards} cards in {segments} segment(s) (merged in {one_segment:?}); a link losing its text: pass {lost_pass:?}; a commit meanwhile {commit_during:?}, a search {search_during:?} ({} found); merge done {merge_left:?} after; merges after a removal {purged}",
        during.units.len()
    );
    assert!(merged_out(&index, &pool, "zyzzyva").await);
    // The catalogue switched off: every card's document deleted (whole segments, which Tantivy drops
    // or merges by itself), the words out of the files.
    index.set_catalogues(&[]);
    let started = std::time::Instant::now();
    index.sync(&pool).await.unwrap();
    let off_pass = started.elapsed();
    let started = std::time::Instant::now();
    let gone = merged_out(&index, &pool, "synthetic").await;
    println!(
        "bench: {n_cards} cards switched off: pass {off_pass:?}; words out of the files {:?} after; index {} MB",
        started.elapsed(),
        walk(&dir) / 1_000_000
    );
    assert!(gone);
    let _ = std::fs::remove_dir_all(&root);
}
fn walk(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| {
            let path = e.path();
            if path.is_dir() {
                walk(&path)
            } else {
                e.metadata().map(|m| m.len()).unwrap_or(0)
            }
        })
        .sum()
}

/// Switching off a catalogue the index holds no document of (an import that read nothing) merges
/// nothing, not even another catalogue's or a link's deleted documents; one with documents merges
/// their words out.
#[sqlx::test(migrations = "../../migrations")]
async fn switching_off_an_empty_catalogue_merges_nothing(pool: PgPool) {
    // Forty cards in the first segment: one deleted document there stays under the merge policy's
    // 5% and waits for a merge after a removal.
    let mut cards = vec![card(1, "Matterhorn", "Mountain", &[], None, 0.5)];
    cards.extend((2..=40).map(|n| card(n, &format!("Peak {n}"), "Mountain", &[], None, 0.1)));
    import(&pool, Catalogue::Wikidata, &cards).await;
    import(&pool, Catalogue::Musicbrainz, &[]).await;
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&["wikidata", "musicbrainz"]);
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    let link = referenced(&pool, "https://example.org/guide", "Alps guide", "alps", 1).await;
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=matterhorn").await),
        ["Matterhorn"]
    );
    // A renamed link leaves its old document deleted in the files (no text lost: no merge).
    sqlx::query("UPDATE resource SET name='Alps guidebook', doc=jsonb_set(doc,'{name}','\"Alps guidebook\"') WHERE id=$1")
        .bind(&link)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=guidebook").await),
        ["Alps guidebook"]
    );
    index.settle();
    assert_eq!(index.purges(), 0);
    assert!(
        index.holds_word("guide"),
        "the old document is still in the files"
    );
    index.set_catalogues(&["wikidata"]);
    index.sync(&pool).await.unwrap();
    index.settle();
    assert_eq!(index.purges(), 0, "MusicBrainz had no document");
    index.set_catalogues(&[]);
    index.sync(&pool).await.unwrap();
    // Most of the segment deleted: the merge policy may take it before the merge after the removal
    // does; either way the words leave the files.
    assert!(merged_out(&index, &pool, "matterhorn").await);
    assert!(!index.holds_word("guide"));
}

/// Card reads without text are bounded: by place, the twice `cap` best known cards are read first
/// and those in the circle or box kept (the answer a read of the whole place gives, when they are
/// `cap`); when they are fewer, the twice `cap` cards nearest to the circle's centre (or each
/// box's) are read too and the best known of all of them listed, however many lie in it. By type,
/// the best known of each type and subtype. A box across the antimeridian holds the cards on both
/// sides.
#[sqlx::test(migrations = "../../migrations")]
async fn card_reads_without_text_are_bounded_by_place_and_type(pool: PgPool) {
    // 450 peaks going north from 46,7, about 111 m apart, the farther the better known.
    let peaks: Vec<Card> = (0..450)
        .map(|n| {
            card(
                n + 1,
                &format!("Peak {n}"),
                "Mountain",
                &[],
                Some((46.0 + 0.001 * n as f64, 7.0)),
                n as f32 / 450.0,
            )
        })
        .collect();
    import(&pool, Catalogue::Wikidata, &peaks).await;
    let mut config = Config::default();
    config.search.text_candidates = 50;
    let app = app(&pool, config);
    // Every peak is in the circle: the 100 best known are, and the best 50 of them are listed.
    let page = names(&common::get(&app, "/v1/search?near=46.0,7.0&radius=100000&limit=50").await);
    assert_eq!(page.len(), 50);
    assert_eq!(page.first().map(String::as_str), Some("Peak 449"));
    // A circle of the first 135 peaks holds none of the 100 best known: of the 100 nearest the
    // best known is listed first, not the best known in the circle (Peak 134).
    let page = names(&common::get(&app, "/v1/search?near=46.0,7.0&radius=15000&limit=50").await);
    assert_eq!(
        page.first().map(String::as_str),
        Some("Peak 99"),
        "{page:?}"
    );
    assert!(
        !page.iter().any(|n| n == "Peak 100" || n == "Peak 134"),
        "{page:?}"
    );
    // Nearest first: the nearest 50.
    let page = names(
        &common::get(
            &app,
            "/v1/search?near=46.0,7.0&radius=100000&sort=distance&limit=50",
        )
        .await,
    );
    assert_eq!(page.first().map(String::as_str), Some("Peak 0"));
    assert_eq!(page.len(), 50);
    // A box of every peak: the best known.
    let page = names(&common::get(&app, "/v1/search?bbox=6.9,45.99,7.1,46.46&limit=50").await);
    assert_eq!(page.len(), 50);
    assert_eq!(page.first().map(String::as_str), Some("Peak 449"));
    // A box of the first 200: the best known of the 100 nearest to its centre (46.095).
    let page = names(&common::get(&app, "/v1/search?bbox=6.9,45.99,7.1,46.1995&limit=50").await);
    assert_eq!(page.len(), 50);
    assert!(
        !page
            .iter()
            .any(|n| n == "Peak 199" || n == "Peak 150" || n == "Peak 0"),
        "{page:?}"
    );
    // By type: the best known of each subtype of Place come first, whichever type they are.
    import(
        &pool,
        Catalogue::Musicbrainz,
        &(0..3)
            .map(|n| {
                let mut c = card(
                    1000 + n,
                    &format!("Glacier {n}"),
                    "Landform",
                    &[],
                    None,
                    1.0,
                );
                c.source_id = format!("place/{n}");
                c
            })
            .collect::<Vec<_>>(),
    )
    .await;
    let page = names(&common::get(&app, "/v1/search?type=Place&limit=5").await);
    assert_eq!(page[..3].len(), 3);
    assert!(
        page[..3].iter().all(|n| n.starts_with("Glacier")),
        "{page:?}"
    );
    assert_eq!(page[3], "Peak 449");
    // Across the antimeridian.
    import(
        &pool,
        Catalogue::Osm,
        &[
            card(
                2001,
                "East of the line",
                "Place",
                &[],
                Some((0.0, 179.9)),
                0.1,
            ),
            card(
                2002,
                "West of the line",
                "Place",
                &[],
                Some((0.0, -179.9)),
                0.2,
            ),
            card(2003, "Far away", "Place", &[], Some((0.0, 0.0)), 0.3),
        ]
        .map(|mut c| {
            c.source_id = c.source_id.replace('Q', "node/");
            c
        }),
    )
    .await;
    let mut page = names(&common::get(&app, "/v1/search?bbox=179,-1,-179,1").await);
    page.sort();
    assert_eq!(page, ["East of the line", "West of the line"]);
}

/// The card paths a search takes besides text, label, type and place: a host, with and without
/// text; text ranked by activity (cards nobody referenced after every referenced link, the best
/// known first); pages through a cursor over cards and links together, each unit once; a dropped
/// catalogue's documents leave the index.
#[sqlx::test(migrations = "../../migrations")]
async fn card_paths_by_host_activity_cursor_and_drop(pool: PgPool) {
    let mut cards: Vec<Card> = (1..=30)
        .map(|n| {
            card(
                n,
                &format!("Ridge {n}"),
                "Mountain",
                &["alps"],
                None,
                n as f32 / 30.0,
            )
        })
        .collect();
    for c in cards.iter_mut().take(5) {
        c.uri = c.uri.replace("en.wikipedia.org", "www.example.net");
    }
    import(&pool, Catalogue::Wikidata, &cards).await;
    for n in 0..5 {
        referenced(
            &pool,
            &format!("https://example.org/ridge-{n}"),
            &format!("Ridge guide {n}"),
            "alps",
            1 + n,
        )
        .await;
    }
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    for path in [
        "/v1/search?host=www.example.net",
        "/v1/search?q=ridge&host=www.example.net",
    ] {
        let mut page = names(&common::get(&app, path).await);
        page.sort();
        assert_eq!(
            page,
            ["Ridge 1", "Ridge 2", "Ridge 3", "Ridge 4", "Ridge 5"],
            "{path}"
        );
    }
    let page = names(&common::get(&app, "/v1/search?q=ridge&sort=activity&limit=7").await);
    assert!(
        page[..5].iter().all(|n| n.starts_with("Ridge guide")),
        "{page:?}"
    );
    assert_eq!(&page[5..], ["Ridge 30", "Ridge 29"]);
    // Every unit once across the pages.
    let mut seen = vec![];
    let mut path = "/v1/search?tags=alps&limit=8".to_owned();
    loop {
        let page = common::get(&app, &path).await;
        seen.extend(names(&page));
        match page["cursor"].as_str() {
            Some(cursor) => path = format!("/v1/search?tags=alps&limit=8&cursor={cursor}"),
            None => break,
        }
    }
    let count = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!((count, seen.len()), (35, 35));
    // Dropped while off: its documents leave the index.
    index.set_catalogues(&["musicbrainz"]);
    store::drop_catalogue(&pool, Catalogue::Wikidata, |_| {})
        .await
        .unwrap();
    index.sync(&pool).await.unwrap();
    let held = index.documents();
    assert!(
        !held.iter().any(|d| d.starts_with("catalogue:")),
        "{held:?}"
    );
    assert_eq!(held.len(), 5);
}

/// A later full import of a catalogue the index has read reaches it through the queue and is not
/// read again; a first import after a drop (its generation starts at 1 again) is read in full.
#[sqlx::test(migrations = "../../migrations")]
async fn a_later_import_is_not_read_again_but_a_first_one_after_a_drop_is(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Matterhorn", "Mountain", &[], None, 0.9)],
    )
    .await;
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&["wikidata"]);
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=matterhorn").await),
        ["Matterhorn"]
    );
    // A re-import: a new card and the old one gone, then its end.
    sqlx::query("UPDATE catalogue_state SET run='import',generation=2 WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    store::upsert(
        &pool,
        Catalogue::Wikidata,
        2,
        &[card(2, "Weisshorn", "Mountain", &[], None, 0.5)],
        None,
    )
    .await
    .unwrap();
    store::finish_import(&pool, Catalogue::Wikidata, 2)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET run=NULL,last_import_at=now()+interval '1 second' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=weisshorn").await),
        ["Weisshorn"]
    );
    assert!(items(&common::get(&app, "/v1/search?q=matterhorn").await).is_empty());
    common::get(&app, "/v1/search?q=weisshorn").await;
    assert_eq!(index.rereads(), 0, "read through the queue, not again");
    // Dropped while the index still holds it, then imported anew: generation 1 again.
    store::drop_catalogue(&pool, Catalogue::Wikidata, |_| {})
        .await
        .unwrap();
    sqlx::query("INSERT INTO catalogue_state(catalogue,run,phase,generation) VALUES('wikidata','import','import',1)")
        .execute(&pool)
        .await
        .unwrap();
    store::upsert(
        &pool,
        Catalogue::Wikidata,
        1,
        &[card(3, "Dom", "Mountain", &[], None, 0.4)],
        None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE catalogue_state SET run=NULL,last_import_at=now()+interval '2 seconds' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(names(&common::get(&app, "/v1/search?q=dom").await), ["Dom"]);
    assert_eq!(index.rereads(), 1);
    let held = index.documents();
    assert_eq!(held.len(), 1, "only the new import's card: {held:?}");
}

/// The rows of `catalogue_card` itself the plans read (its indexes' entries left out): those each
/// scan of the table returned or filtered out, over all its loops.
fn card_heap_rows_read(plans: &[Value]) -> u64 {
    fn walk(node: &Value) -> u64 {
        let rows = |k: &str| node[k].as_f64().unwrap_or(0.0);
        let own = if node["Relation Name"] == "catalogue_card" {
            ((rows("Actual Rows")
                + rows("Rows Removed by Filter")
                + rows("Rows Removed by Index Recheck"))
                * rows("Actual Loops").max(1.0)) as u64
        } else {
            0
        };
        own + node["Plans"]
            .as_array()
            .into_iter()
            .flatten()
            .map(walk)
            .sum::<u64>()
    }
    plans
        .iter()
        .flat_map(|p| p.as_array().cloned().unwrap_or_default())
        .map(|p| walk(&p["Plan"]))
        .sum()
}
/// The catalogue rows the plans read: those each scan of `catalogue_card` or of its indexes
/// returned or filtered out, over all its loops.
fn card_rows_read(plans: &[Value]) -> u64 {
    fn walk(node: &Value) -> u64 {
        let on_cards = node["Relation Name"] == "catalogue_card"
            || node["Index Name"]
                .as_str()
                .is_some_and(|i| i.starts_with("catalogue_card"));
        let rows = |k: &str| node[k].as_f64().unwrap_or(0.0);
        let own = if on_cards {
            ((rows("Actual Rows")
                + rows("Rows Removed by Filter")
                + rows("Rows Removed by Index Recheck"))
                * rows("Actual Loops").max(1.0)) as u64
        } else {
            0
        };
        own + node["Plans"]
            .as_array()
            .into_iter()
            .flatten()
            .map(walk)
            .sum::<u64>()
    }
    plans
        .iter()
        .flat_map(|p| p.as_array().cloned().unwrap_or_default())
        .map(|p| walk(&p["Plan"]))
        .sum()
}

/// Reads without text go catalogue by catalogue, each in its `(catalogue, …)` index's order: the
/// cards of a catalogue switched off but not dropped are never read, and by type only each type's
/// best known are (not the better known cards of other types). A host is read in its index's
/// order too, and a place in each catalogue's own `point` index, nearest first.
#[sqlx::test(migrations = "../../migrations")]
async fn card_reads_without_text_skip_a_catalogue_that_is_off(pool: PgPool) {
    // On: 2,000 people and 30 lesser known mountains. Off: 2,000 mountains better known than
    // anything on, and nearer to 46,7 than any of them, so an index not led by the catalogue
    // would read them all first, in fame order or nearest first.
    let mut on: Vec<Card> = (0..2000)
        .map(|n| {
            card(
                n + 1,
                &format!("Person {n}"),
                "Person",
                &[],
                None,
                0.3 + n as f32 / 10_000.0,
            )
        })
        .collect();
    on.extend((0..30).map(|n| {
        card(
            5000 + n,
            &format!("Hill {n}"),
            "Mountain",
            &[],
            Some((46.0 + 0.01 * n as f64, 7.0)),
            n as f32 / 100.0,
        )
    }));
    import(&pool, Catalogue::Wikidata, &on).await;
    let off: Vec<Card> = (0..2000)
        .map(|n| {
            let mut c = card(
                10_000 + n,
                &format!("Alp {n}"),
                "Mountain",
                &[],
                Some((46.0 + 0.0001 * n as f64, 7.0)),
                0.6 + n as f32 / 10_000.0,
            );
            c.source_id = format!("place/{n}");
            c
        })
        .collect();
    import(&pool, Catalogue::Osm, &off).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.catalogues.osm.enabled = false;
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    for (path, first) in [
        ("/v1/search?type=Mountain&limit=20", "Hill 29"),
        ("/v1/search?limit=20", "Person 1999"),
        ("/v1/search?host=en.wikipedia.org&limit=20", "Person 1999"),
        ("/v1/search?near=46.0,7.0&radius=100000&limit=20", "Hill 29"),
        (
            "/v1/search?near=46.0,7.0&radius=100000&sort=distance&limit=20",
            "Hill 0",
        ),
        ("/v1/search?bbox=6.9,45.9,7.1,46.4&limit=20", "Hill 29"),
    ] {
        api::record_card_read_plans();
        let page = names(&common::get(&app, path).await);
        let read = card_rows_read(&api::card_read_plans());
        assert_eq!(page.first().map(String::as_str), Some(first), "{path}");
        assert!(!page.iter().any(|n| n.starts_with("Alp")), "{path}");
        // With a place, the best known are 40 index entries to their end, 40 in the bitmap and 40
        // rows; then the 30 hills.
        assert!(read > 0 && read <= 160, "{path}: {read} card rows read");
    }
}

/// The catalogue indexes and the index entries the shared-key check (`ambiguous_keys`, the card
/// read through `catalogue_card_keys_idx`) read: each index scan's entries, over its loops.
fn key_check_reads(plans: &[Value]) -> (std::collections::BTreeSet<String>, u64) {
    fn walk(node: &Value, indexes: &mut std::collections::BTreeSet<String>, entries: &mut u64) {
        if let Some(index) = node["Index Name"].as_str() {
            indexes.insert(index.to_owned());
            let rows = |k: &str| node[k].as_f64().unwrap_or(0.0);
            *entries += (rows("Actual Rows") * rows("Actual Loops").max(1.0)) as u64;
        }
        for child in node["Plans"].as_array().into_iter().flatten() {
            walk(child, indexes, entries);
        }
    }
    let (mut indexes, mut entries) = (Default::default(), 0);
    for plan in plans
        .iter()
        .flat_map(|p| p.as_array().cloned().unwrap_or_default())
    {
        if plan.to_string().contains("\"catalogue_card_keys_idx\"") {
            walk(&plan["Plan"], &mut indexes, &mut entries);
        }
    }
    (indexes, entries)
}

/// A key two catalogues' listed cards share is checked through the key index alone: the
/// catalogue is never narrowed through an index of its cards (ANDed with the key's bitmap, that
/// is every card of the catalogue, once per key), so the index entries the check reads stay the
/// same however many cards the catalogues hold.
#[sqlx::test(migrations = "../../migrations")]
async fn a_shared_key_check_reads_the_key_index_alone(pool: PgPool) {
    const MBID: &str = "0383dadf-2a4e-4d10-a46a-e9e041da8eb3";
    let mut item = card(1, "Shared Band", "MusicGroup", &[], None, 1.0);
    item.keys.push(format!("mb:artist:{MBID}"));
    import(&pool, Catalogue::Wikidata, &[item]).await;
    let mut artist = card(2, "Shared Band", "MusicGroup", &[], None, 1.0);
    artist.source_id = format!("artist/{MBID}");
    artist.uri = format!("https://musicbrainz.org/artist/{MBID}");
    artist.keys = vec![format!("mb:artist:{MBID}")];
    import(&pool, Catalogue::Musicbrainz, &[artist]).await;
    // Many catalogues' cards (each a small share of the table, which an index of the catalogue
    // would narrow to) and many MusicBrainz cards, none holding the key.
    let more = |catalogue: &'static str, from: i32, count: i32| {
        let pool = pool.clone();
        async move {
            sqlx::query("INSERT INTO catalogue_card(catalogue,source,source_id,uri,type,name,keys,fame,content_hash,seen_generation) SELECT $1,$1,'x/'||n,'https://'||$1||'.example/'||n,'Thing','Thing '||n,ARRAY[$1||':'||n],0,sha256(($1||n)::bytea),1 FROM generate_series($2::int,$2+$3-1) n")
                .bind(catalogue)
                .bind(from)
                .bind(count)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("ANALYZE catalogue_card")
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    for catalogue in [
        "osm",
        "openalex",
        "podcastindex",
        "tranco",
        "software",
        "gleif",
        "openfoodfacts",
    ] {
        more(catalogue, 0, 300).await;
    }
    more("musicbrainz", 0, 3000).await;
    let app = app(&pool, Config::default());
    let check = || async {
        api::record_card_read_plans();
        let page = names(&common::get(&app, "/v1/search?limit=20").await);
        assert_eq!(
            page.iter().filter(|n| *n == "Shared Band").count(),
            1,
            "merged: {page:?}"
        );
        key_check_reads(&api::card_read_plans())
    };
    let (indexes, entries) = check().await;
    assert_eq!(
        indexes.into_iter().collect::<Vec<_>>(),
        ["catalogue_card_keys_idx"]
    );
    more("musicbrainz", 3000, 20_000).await;
    let (indexes, grown) = check().await;
    assert_eq!(
        indexes.into_iter().collect::<Vec<_>>(),
        ["catalogue_card_keys_idx"]
    );
    assert_eq!(grown, entries, "index entries read");
    assert!(entries <= 8, "{entries} index entries read");
}

/// One character found inside names (a CJK character here), which the index leaves to Postgres,
/// still lists the catalogue cards that hold it: the best known of each catalogue's best known
/// (twice the candidates), read in fame order, with the character in their name.
#[sqlx::test(migrations = "../../migrations")]
async fn one_character_inside_names_finds_catalogue_cards(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[
            card(
                1,
                "東京タワー",
                "LandmarksOrHistoricalBuildings",
                &[],
                None,
                0.9,
            ),
            card(2, "京都", "City", &[], None, 0.8),
            card(3, "Mount Fuji", "Mountain", &[], None, 0.7),
        ],
    )
    .await;
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    // 東
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=%E6%9D%B1").await),
        ["東京タワー"]
    );
    // 京
    let mut both = names(&common::get(&app, "/v1/search?q=%E4%BA%AC").await);
    both.sort();
    assert_eq!(both, ["京都", "東京タワー"]);
    // With a type, those of it.
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=%E4%BA%AC&type=City").await),
        ["京都"]
    );
}

/// One character inside names reads each catalogue's own twice `cap` best known cards, not the
/// twice `cap` best known of all catalogues together: a catalogue whose cards are less known
/// still lists those whose name holds the character.
#[sqlx::test(migrations = "../../migrations")]
async fn one_character_reads_each_catalogue_s_best_known(pool: PgPool) {
    // Wikidata: 30 well known cards without the character. MusicBrainz: 3 lesser known with it.
    let famous: Vec<Card> = (1..=30)
        .map(|n| card(n, &format!("Famous {n}"), "Person", &[], None, 0.9))
        .collect();
    import(&pool, Catalogue::Wikidata, &famous).await;
    let cats: Vec<Card> = (1..=3)
        .map(|n| {
            let mut c = card(100 + n, &format!("猫 {n}"), "MusicGroup", &[], None, 0.1);
            c.source_id = format!("artist/{n}");
            c
        })
        .collect();
    import(&pool, Catalogue::Musicbrainz, &cats).await;
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    let mut config = Config::default();
    // Twice cap (10) is under each catalogue's count of Wikidata's 30.
    config.search.text_candidates = 5;
    let mut state = AppState::new(pool.clone(), config).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    let mut found = names(&common::get(&app, "/v1/search?q=%E7%8C%AB").await);
    found.sort();
    assert_eq!(found, ["猫 1", "猫 2", "猫 3"]);
}

/// A read of a catalogue's best known cards ends at the last of them by fame, then by ID: of cards
/// all as known as each other it looks at the first by ID, no more and no fewer, and a catalogue
/// of fewer cards is read whole.
#[sqlx::test(migrations = "../../migrations")]
async fn the_best_known_end_among_cards_of_one_fame(pool: PgPool) {
    let named = |n: usize| match n % 3 {
        0 => format!("猫 {n}"),
        _ => format!("Card {n}"),
    };
    let many: Vec<Card> = (1..=200)
        .map(|n| card(n, &named(n), "Person", &[], None, 0.5))
        .collect();
    import(&pool, Catalogue::Wikidata, &many).await;
    let few: Vec<Card> = (201..=212)
        .map(|n| {
            let mut c = card(n, &named(n), "MusicGroup", &[], None, 0.5);
            c.source_id = format!("artist/{n}");
            c
        })
        .collect();
    import(&pool, Catalogue::Musicbrainz, &few).await;
    // Twice cap (20) best known of each catalogue.
    let mut expected: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM (SELECT name,row_number() OVER (PARTITION BY catalogue ORDER BY fame DESC,id) AS nth FROM catalogue_card) c WHERE nth<=40 AND name LIKE '猫%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!((16..=18).contains(&expected.len()), "{expected:?}");
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let mut state = AppState::new(pool.clone(), config).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    let mut found = names(&common::get(&app, "/v1/search?q=%E7%8C%AB&limit=100").await);
    found.sort();
    expected.sort();
    assert_eq!(found, expected);
}

/// Whether a key two catalogues' listed cards share names one card of each (so the cards merge)
/// is read through the key index, at most two cards per key and catalogue: a catalogue of many
/// cards that holds the key once is not read through to prove there is no second card, and a key
/// 400 cards of one catalogue hold costs two of them for that catalogue. The other catalogue's
/// check of it goes once through the key's holders (the key index does not tell catalogues
/// apart), not once per catalogue as a count of every holder did (828 rows here).
#[sqlx::test(migrations = "../../migrations")]
async fn a_shared_key_is_checked_through_the_key_index(pool: PgPool) {
    const MBID: &str = "0383dadf-2a4e-4d10-a46a-e9e041da8eb3";
    const ISRC: &str = "isrc:GBUM71029604";
    let mut item = card(1, "Shared Band", "MusicGroup", &[], None, 1.0);
    item.keys.push(format!("mb:artist:{MBID}"));
    item.keys.push(ISRC.into());
    import(&pool, Catalogue::Wikidata, &[item]).await;
    let mut artist = card(2, "Shared Band", "MusicGroup", &[], None, 1.0);
    artist.source_id = format!("artist/{MBID}");
    artist.uri = format!("https://musicbrainz.org/artist/{MBID}");
    artist.keys = vec![format!("mb:artist:{MBID}")];
    let mut others: Vec<Card> = (0..3000)
        .map(|n| {
            let mut c = card(10 + n, &format!("Band {n}"), "MusicGroup", &[], None, 0.2);
            c.source_id = format!("artist/{n:08}-0000-4000-8000-000000000000");
            c.uri = format!("https://musicbrainz.org/artist/{n:08}-0000-4000-8000-000000000000");
            c.keys = vec![format!("mb:artist:{n:08}-0000-4000-8000-000000000000")];
            c
        })
        .collect();
    others.push(artist);
    // 400 recordings holding one ISRC, better known than the other bands.
    others.extend((0..400).map(|n| {
        let mut c = card(
            5000 + n,
            &format!("Dup {n}"),
            "MusicRecording",
            &[],
            None,
            0.9,
        );
        c.source_id = format!("recording/{n:08}-0000-4000-8000-000000000001");
        c.uri = format!("https://musicbrainz.org/recording/{n:08}-0000-4000-8000-000000000001");
        c.keys = vec![
            format!("mb:recording:{n:08}-0000-4000-8000-000000000001"),
            ISRC.into(),
        ];
        c
    }));
    import(&pool, Catalogue::Musicbrainz, &others).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    api::record_card_read_plans();
    let page = names(&common::get(&app, "/v1/search?limit=20").await);
    let read = card_heap_rows_read(&api::card_read_plans());
    assert_eq!(
        page.iter().filter(|n| *n == "Shared Band").count(),
        1,
        "merged: {page:?}"
    );
    assert!(page.iter().any(|n| n.starts_with("Dup ")), "{page:?}");
    assert!(read <= 500, "{read} card rows read from the table");
}

/// Every read a one-character search makes while it holds its turn stops with the turn's budget,
/// the catalogue cards' too: held up past it (here by a lock on `catalogue_card`), the search
/// answers 503 with `Retry-After: 1`, counted once as `budget`, and the statement is cancelled
/// in Postgres (it no longer waits for the lock).
#[sqlx::test(migrations = "../../migrations")]
async fn a_one_character_card_read_stops_with_the_budget(pool: PgPool) {
    let _counted = BUSY_COUNTED.lock().await;
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(
            1,
            "東京タワー",
            "LandmarksOrHistoricalBuildings",
            &[],
            None,
            0.9,
        )],
    )
    .await;
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    assert_eq!(
        names(&common::get(&app, "/v1/search?q=%E6%9D%B1").await),
        ["東京タワー"]
    );
    index.set_bounds(1, std::time::Duration::from_millis(500));
    let spent = pinakes_core::telemetry::search_index_busy_count("budget");
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE catalogue_card IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let answer = status_of(&app, "/v1/search?q=%E6%9D%B1").await;
    let took = started.elapsed();
    let cancelled = no_statement_waits(&pool).await;
    lock.rollback().await.unwrap();
    assert_eq!(answer, (503, Some("1".into())));
    assert!(
        took < std::time::Duration::from_secs(4),
        "{took:?}: the budget, not the pool's 5 s"
    );
    assert!(cancelled, "the card read still waits for the lock");
    assert_eq!(
        pinakes_core::telemetry::search_index_busy_count("budget"),
        spent + 1
    );
}

/// Each catalogue whose cards have places has its own two `point` indexes (geometry and geography, partial on it), which
/// the reads near a place use one catalogue at a time.
#[sqlx::test(migrations = "../../migrations")]
async fn every_placed_catalogue_has_its_own_point_indexes(pool: PgPool) {
    for catalogue in Catalogue::ALL.into_iter().filter(|c| c.placed()) {
        for kind in ["point", "geography"] {
            let name = format!("catalogue_card_{kind}_{}_idx", catalogue.name());
            let definition: Option<String> =
                sqlx::query_scalar("SELECT indexdef FROM pg_indexes WHERE indexname=$1")
                    .bind(&name)
                    .fetch_optional(&pool)
                    .await
                    .unwrap();
            let definition = definition.unwrap_or_else(|| panic!("{name} is missing"));
            assert!(
                definition.contains(&format!("catalogue = '{}'", catalogue.name())),
                "{definition}"
            );
        }
    }
}

/// The tests that count busy searches (`pinakes_search_index_busy_total`, one counter for the
/// whole binary) run one at a time, so each asserts its own count.
static BUSY_COUNTED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// A search's status and `Retry-After` header, asked by the client `127.0.0.2`.
async fn status_of(app: &axum::Router, path: &str) -> (u16, Option<String>) {
    use tower::ServiceExt;
    let mut request = axum::http::Request::builder()
        .uri(path)
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.2:1234".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    let retry = response
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_owned());
    (response.status().as_u16(), retry)
}
/// Whether no backend of this database waits for a lock within two seconds: a statement held up
/// by a lock was cancelled, not left waiting after its search answered.
async fn no_statement_waits(pool: &PgPool) -> bool {
    for _ in 0..200 {
        if common::lock_waiters(pool).await == 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// Excluded types, labels and a wide box with a type are served from index branches, never by a
/// walk of a catalogue's cards in fame order or of every point in the box: `exclude_type` that
/// covers every type a catalogue's cards have reads none of its cards, other excluded types read
/// the types let in each in its index's order, a rare label is read through the labels index
/// (in a box too), a rare type in a place dense with other cards is read in the type's index
/// order kept in the place (beside the nearest, which look at a bounded number of cards), and a
/// host with a type is read by the type.
#[sqlx::test(migrations = "../../migrations")]
async fn card_reads_without_text_stay_bounded_for_excluded_types_labels_and_wide_boxes(
    pool: PgPool,
) {
    // 3,000 well known people near 46,7 and 20 little known labelled mountains a bit further out.
    let mut cards: Vec<Card> = (0..3000)
        .map(|n| {
            card(
                n + 1,
                &format!("Person {n}"),
                "Person",
                &[],
                Some((46.0 + 0.0001 * n as f64, 7.0)),
                0.5 + n as f32 / 10_000.0,
            )
        })
        .collect();
    cards.extend((0..20).map(|n| {
        card(
            5000 + n,
            &format!("Peak {n}"),
            "Mountain",
            &["rare-peak"],
            Some((46.4 + 0.001 * n as f64, 7.4)),
            0.01 + n as f32 / 1000.0,
        )
    }));
    import(&pool, Catalogue::Wikidata, &cards).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    for (path, peaks) in [
        ("/v1/search?exclude_type=Thing&limit=20", 0),
        ("/v1/search?exclude_type=Person&limit=20", 20),
        ("/v1/search?tags=rare-peak&limit=20", 20),
        (
            "/v1/search?bbox=6.5,45.5,7.5,46.5&tags=rare-peak&limit=20",
            20,
        ),
        (
            "/v1/search?bbox=-20.0,30.0,20.0,60.0&type=Mountain&limit=20",
            20,
        ),
        (
            "/v1/search?bbox=6.9,45.9,7.5,46.5&type=Mountain&limit=20",
            20,
        ),
        (
            "/v1/search?near=46.0,7.0&radius=100000&type=Mountain&limit=20",
            20,
        ),
        (
            "/v1/search?host=en.wikipedia.org&type=Mountain&limit=20",
            20,
        ),
        (
            "/v1/search?host=en.wikipedia.org&exclude_type=Person&limit=20",
            20,
        ),
    ] {
        api::record_card_read_plans();
        let page = names(&common::get(&app, path).await);
        let read = card_rows_read(&api::card_read_plans());
        assert_eq!(page.len(), peaks, "{path}: {page:?}");
        assert!(
            page.iter().all(|n| n.starts_with("Peak")),
            "{path}: {page:?}"
        );
        // CARD_SCAN (20) times the 20 candidates at most for a filtered nearest read, and a
        // few probes: never the 3,020 cards.
        assert!(read <= 600, "{path}: {read} card rows read");
    }
}

/// More types let in than one read has branches (64) are read in several reads, merged by fame:
/// the best known of the types past the first 64 are listed too, not left to a read of the
/// catalogue in fame order that the excluded, better known cards fill.
#[sqlx::test(migrations = "../../migrations")]
async fn more_types_than_branches_are_read_in_several_reads(pool: PgPool) {
    let mut types: Vec<String> = pinakes_core::model::subtypes(&["Thing".to_string()])
        .into_iter()
        .filter(|t| t != "Person" && t != "Thing")
        .collect();
    types.sort();
    types.truncate(80);
    // 2,000 well known people, then one card of each of 80 types, better known the later its
    // type sorts: the best known 20 are of types past the first 64.
    let mut cards: Vec<Card> = (0..2000)
        .map(|n| card(n + 1, &format!("Person {n}"), "Person", &[], None, 0.9))
        .collect();
    cards.extend(types.iter().enumerate().map(|(i, t)| {
        card(
            5000 + i,
            &format!("Kind {i:02}"),
            t,
            &[],
            None,
            0.1 + i as f32 / 1000.0,
        )
    }));
    import(&pool, Catalogue::Wikidata, &cards).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    let mut page = names(&common::get(&app, "/v1/search?exclude_type=Person&limit=20").await);
    page.sort();
    let best: Vec<String> = (60..80).map(|i| format!("Kind {i:02}")).collect();
    assert_eq!(page, best);
}

/// A search without text that may list catalogue cards takes a turn of the text searches (their
/// share per client and their budget): with none free within the budget it answers 503 with
/// `Retry-After: 1`, counted as `turn`. With every catalogue off it reads no card and waits for
/// no turn.
#[sqlx::test(migrations = "../../migrations")]
async fn a_search_without_text_takes_a_turn_of_the_text_searches(pool: PgPool) {
    let _counted = BUSY_COUNTED.lock().await;
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Mont Blanc", "Mountain", &[], None, 0.9)],
    )
    .await;
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    let mut off = Config::default();
    off.catalogues.enabled = false;
    let mut state = AppState::new(pool.clone(), off).unwrap();
    state.search_index = index.clone();
    let off = api::router(state);
    assert_eq!(
        names(&common::get(&app, "/v1/search").await),
        ["Mont Blanc"]
    );
    index.set_bounds(1, std::time::Duration::from_millis(300));
    let turns = pinakes_core::telemetry::search_index_busy_count("turn");
    let held = index.hold_turn().unwrap();
    assert_eq!(status_of(&app, "/v1/search").await, (503, Some("1".into())));
    assert_eq!(
        pinakes_core::telemetry::search_index_busy_count("turn"),
        turns + 1
    );
    assert_eq!(status_of(&off, "/v1/search").await.0, 200);
    drop(held);
    index.set_bounds(1, std::time::Duration::from_secs(30));
    assert_eq!(status_of(&app, "/v1/search").await.0, 200);
}

/// A search without text reads the cards within its turn's budget, and the read held up past it
/// (here by a lock on `catalogue_card`) is cancelled in Postgres: the search answers 503 with
/// `Retry-After: 1`, counted once as `budget`, and no statement keeps waiting for the lock.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_read_without_text_stops_with_the_budget(pool: PgPool) {
    let _counted = BUSY_COUNTED.lock().await;
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Mont Blanc", "Mountain", &[], None, 0.9)],
    )
    .await;
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
    state.search_index = index.clone();
    let app = api::router(state);
    assert_eq!(
        names(&common::get(&app, "/v1/search").await),
        ["Mont Blanc"]
    );
    index.set_bounds(1, std::time::Duration::from_millis(500));
    let spent = pinakes_core::telemetry::search_index_busy_count("budget");
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE catalogue_card IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let answer = status_of(&app, "/v1/search").await;
    let took = started.elapsed();
    let cancelled = no_statement_waits(&pool).await;
    lock.rollback().await.unwrap();
    assert_eq!(answer, (503, Some("1".into())));
    assert!(
        took < std::time::Duration::from_secs(4),
        "{took:?}: the budget, not the pool's 5 s"
    );
    assert!(cancelled, "the card read still waits for the lock");
    assert_eq!(
        pinakes_core::telemetry::search_index_busy_count("budget"),
        spent + 1
    );
}

/// A label on many little-known cards, behind many better-known cards without it, is read from a
/// bounded number of cards: those holding it among the best known, and at most `CARD_SCAN` times
/// the candidates that the labels index gives, never every card holding it. Its cards are listed.
#[sqlx::test(migrations = "../../migrations")]
async fn a_common_label_without_text_reads_a_bounded_number_of_cards(pool: PgPool) {
    // 3,000 well known people without the label, 4,000 little-known songs with it.
    let mut cards: Vec<Card> = (0..3000)
        .map(|n| {
            card(
                n + 1,
                &format!("Person {n}"),
                "Person",
                &[],
                None,
                0.5 + n as f32 / 10_000.0,
            )
        })
        .collect();
    cards.extend((0..4000).map(|n| {
        card(
            10_000 + n,
            &format!("Song {n}"),
            "MusicRecording",
            &["common-tag"],
            None,
            0.01 + n as f32 / 1_000_000.0,
        )
    }));
    import(&pool, Catalogue::Wikidata, &cards).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    api::record_card_read_plans();
    let page = names(&common::get(&app, "/v1/search?tags=common-tag&limit=20").await);
    let read = card_heap_rows_read(&api::card_read_plans());
    assert_eq!(page.len(), 20, "{page:?}");
    assert!(page.iter().all(|n| n.starts_with("Song")), "{page:?}");
    // The probe (40), the fame-ordered scan (20 x 20) and the labels index's first 400: never
    // the 4,000 songs.
    assert!(read <= 1_200, "{read} card rows read from the table");
}

/// Excluded types are read from the types each catalogue's cards have, kept until its cards
/// change: a card of a new type written after a search is listed by the next one.
#[sqlx::test(migrations = "../../migrations")]
async fn the_types_read_follow_a_write_of_the_catalogue(pool: PgPool) {
    store::ensure_state(&pool, Catalogue::Wikidata)
        .await
        .unwrap();
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(1, "Ada", "Person", &[], None, 0.9)],
    )
    .await;
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    assert!(names(&common::get(&app, "/v1/search?exclude_type=Person").await).is_empty());
    store::upsert(
        &pool,
        Catalogue::Wikidata,
        1,
        &[card(2, "Mont Blanc", "Mountain", &[], None, 0.8)],
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        names(&common::get(&app, "/v1/search?exclude_type=Person").await),
        ["Mont Blanc"]
    );
}

/// A common label lists its best known cards: those holding it among each catalogue's best known
/// are read in fame order, whatever cards the labels index gives first.
#[sqlx::test(migrations = "../../migrations")]
async fn a_common_label_lists_its_best_known_cards(pool: PgPool) {
    // Written first, so the labels index gives them first: 4,000 little-known songs with the
    // label. Then 22 well known people without it, and 20 stars with it, a little less known
    // than the people: two of them past the first 40 best known the search reads first, all
    // within the 44 best known each of the nine catalogues looks at (20 times 20, shared).
    let mut cards: Vec<Card> = (0..4000)
        .map(|n| {
            card(
                10_000 + n,
                &format!("Song {n}"),
                "MusicRecording",
                &["common-tag"],
                None,
                0.01,
            )
        })
        .collect();
    cards.extend((0..22).map(|n| card(n + 1, &format!("Person {n}"), "Person", &[], None, 0.9)));
    cards.extend((0..20).map(|n| {
        card(
            1_000 + n,
            &format!("Star {n}"),
            "MusicGroup",
            &["common-tag"],
            None,
            0.8,
        )
    }));
    import(&pool, Catalogue::Wikidata, &cards).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    let page = names(&common::get(&app, "/v1/search?tags=common-tag&limit=20").await);
    assert_eq!(page.len(), 20, "{page:?}");
    assert!(page.iter().all(|n| n.starts_with("Star")), "{page:?}");
}

/// A common label in a small place is read from a bounded number of cards: the labels index's
/// first cards holding it are checked against the place, and the nearest cards to the place are
/// read too, so the label's cards in the place are listed without reading every card holding it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_common_label_in_a_small_place_reads_a_bounded_number_of_cards(pool: PgPool) {
    // 4,000 cards with the label far away (written first, so the labels index gives them first),
    // then 20 with it in a small box near 46,7.
    let mut cards: Vec<Card> = (0..4000)
        .map(|n| {
            card(
                10_000 + n,
                &format!("Far {n}"),
                "Restaurant",
                &["common-tag"],
                Some((-30.0 + (n % 50) as f64, 100.0 + (n / 50) as f64 * 0.1)),
                0.5,
            )
        })
        .collect();
    cards.extend((0..20).map(|n| {
        card(
            n + 1,
            &format!("Near {n}"),
            "Restaurant",
            &["common-tag"],
            Some((46.0 + 0.001 * n as f64, 7.0)),
            0.01,
        )
    }));
    import(&pool, Catalogue::Wikidata, &cards).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    api::record_card_read_plans();
    let page = names(
        &common::get(
            &app,
            "/v1/search?tags=common-tag&bbox=6.9,45.9,7.1,46.1&limit=20",
        )
        .await,
    );
    let read = card_heap_rows_read(&api::card_read_plans());
    assert_eq!(page.len(), 20, "{page:?}");
    assert!(page.iter().all(|n| n.starts_with("Near")), "{page:?}");
    assert!(read <= 1_200, "{read} card rows read from the table");
}

/// The types a catalogue's cards have are read once and kept: a second search with excluded
/// types reads no type again; while a run writes the catalogue, its batches don't make the next
/// search read them again either.
#[sqlx::test(migrations = "../../migrations")]
async fn the_types_read_are_kept_between_searches_and_a_run_s_batches(pool: PgPool) {
    // The catalogue's state row, as a daemon keeps one for each catalogue.
    store::ensure_state(&pool, Catalogue::Wikidata)
        .await
        .unwrap();
    import(
        &pool,
        Catalogue::Wikidata,
        &[
            card(1, "Ada", "Person", &[], None, 0.9),
            card(2, "Mont Blanc", "Mountain", &[], None, 0.8),
        ],
    )
    .await;
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    // A probe of the types is the recursive read of the type index.
    let probes = || {
        api::card_read_plans()
            .iter()
            .filter(|p| p.to_string().contains("Recursive Union"))
            .count()
    };
    api::record_card_read_plans();
    common::get(&app, "/v1/search?exclude_type=Person").await;
    assert_eq!(probes(), 1);
    api::record_card_read_plans();
    common::get(&app, "/v1/search?exclude_type=Person").await;
    assert_eq!(probes(), 0, "a second search reads the types again");
    // A run's batch moves the state row; the types read stay.
    sqlx::query("UPDATE catalogue_state SET run='update' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    store::upsert(
        &pool,
        Catalogue::Wikidata,
        1,
        &[card(3, "Matterhorn", "Mountain", &[], None, 0.7)],
        None,
    )
    .await
    .unwrap();
    api::record_card_read_plans();
    let page = names(&common::get(&app, "/v1/search?exclude_type=Person").await);
    assert_eq!(
        probes(),
        0,
        "a run's batch makes the next search read the types again"
    );
    assert_eq!(page, ["Mont Blanc", "Matterhorn"]);
}

/// A rare label with excluded types (or a type) reads a bounded number of cards: the reads by
/// type that follow the others share `CARD_SCAN` times the candidates over the types let in, and
/// run only while the page is not full.
#[sqlx::test(migrations = "../../migrations")]
async fn a_rare_label_with_excluded_types_reads_a_bounded_number_of_cards(pool: PgPool) {
    let mut types: Vec<String> = pinakes_core::model::subtypes(&["Thing".to_string()])
        .into_iter()
        .filter(|t| t != "Person" && t != "Thing" && t != "Mountain")
        .collect();
    types.sort();
    types.truncate(80);
    // 80 types of 50 well known cards each without the label, and 10 little-known mountains
    // with it.
    let mut cards: Vec<Card> = types
        .iter()
        .enumerate()
        .flat_map(|(i, t)| {
            (0..50).map(move |n| {
                card(
                    1 + i * 50 + n,
                    &format!("Kind {i} {n}"),
                    t,
                    &[],
                    None,
                    0.5 + n as f32 / 1000.0,
                )
            })
        })
        .collect();
    cards.extend((0..10).map(|n| {
        card(
            9_000 + n,
            &format!("Peak {n}"),
            "Mountain",
            &["rare-peak"],
            None,
            0.01,
        )
    }));
    import(&pool, Catalogue::Wikidata, &cards).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    for path in [
        "/v1/search?tags=rare-peak&exclude_type=Person&limit=20",
        "/v1/search?tags=rare-peak&type=Mountain&limit=20",
    ] {
        api::record_card_read_plans();
        let mut page = names(&common::get(&app, path).await);
        let read = card_heap_rows_read(&api::card_read_plans());
        page.sort();
        assert_eq!(page.len(), 10, "{path}: {page:?}");
        assert!(
            page.iter().all(|n| n.starts_with("Peak")),
            "{path}: {page:?}"
        );
        // The probe (40), the fame-ordered scan (400), the labels index (10) and the reads by
        // type sharing 400: never 40 for each of 80 types.
        assert!(
            read <= 1_200,
            "{path}: {read} card rows read from the table"
        );
    }
}

/// The cards of a catalogue switched off but not dropped count toward the labels index's read
/// like any other card, so they never make it read every card holding the label: here they use
/// up the read, and the label's cards of a catalogue that is on are listed again once the
/// catalogue switched off is dropped.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalogue_switched_off_adds_nothing_to_the_labels_read(pool: PgPool) {
    // Off (written first, so the labels index gives them first): 4,000 MusicBrainz cards with
    // the label.
    let off: Vec<Card> = (0..4000)
        .map(|n| {
            let mut c = card(
                10_000 + n,
                &format!("Off {n}"),
                "MusicRecording",
                &["common-tag"],
                None,
                0.9,
            );
            c.source_id = format!("recording/{n}");
            c
        })
        .collect();
    import(&pool, Catalogue::Musicbrainz, &off).await;
    // On: 20,000 well known Wikidata cards without the label (far more than the best known the
    // search reads first, and more than the label's holders, so a read of the catalogues that
    // are on through their own index costs more than the label's), then 20 little-known ones
    // with it: only the labels read finds them.
    let mut on: Vec<Card> = (0..20_000)
        .map(|n| card(100_000 + n, &format!("Known {n}"), "Person", &[], None, 0.5))
        .collect();
    on.extend((0..20).map(|n| {
        card(
            n + 1,
            &format!("On {n}"),
            "Person",
            &["common-tag"],
            None,
            0.01,
        )
    }));
    import(&pool, Catalogue::Wikidata, &on).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.catalogues.musicbrainz.enabled = false;
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    api::record_card_read_plans();
    let page = names(&common::get(&app, "/v1/search?tags=common-tag&limit=20").await);
    let read = card_heap_rows_read(&api::card_read_plans());
    // The switched-off catalogue's cards are never listed, and its 4,000 holders are not read.
    assert!(page.iter().all(|n| n.starts_with("On")), "{page:?}");
    assert!(read <= 1_200, "{read} card rows read from the table");
    // Dropped, they no longer count: the labels read finds the 20.
    sqlx::query("DELETE FROM catalogue_card WHERE catalogue='musicbrainz'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let page = names(&common::get(&app, "/v1/search?tags=common-tag&limit=20").await);
    assert_eq!(page.len(), 20, "{page:?}");
    assert!(page.iter().all(|n| n.starts_with("On")), "{page:?}");
}

/// `sort=recent` lists referenced resources first (by `newest_at` descending) and unreferenced
/// catalogue cards after them (by `fame` descending), both without text and with `q`, includes
/// catalogue cards in `facet`, deduplicates across `collapse=group` and cursors across the
/// boundary; `referenced=true`, `sort=trending` and `author=` keep excluding unreferenced cards.
#[sqlx::test(migrations = "../../migrations")]
async fn sort_recent_lists_referenced_by_newest_at_then_catalogue_cards_by_fame(pool: PgPool) {
    import(
        &pool,
        Catalogue::Wikidata,
        &[
            card(1, "Mont Blanc", "Mountain", &["alps"], None, 0.95),
            card(2, "Matterhorn", "Mountain", &["alps", "peak"], None, 0.9),
            card(3, "Dufourspitze", "Mountain", &["alps"], None, 0.3),
            card(4, "Eiger", "Mountain", &["alps"], None, 0.7),
            card(5, "Peak Famous", "Mountain", &["alps"], None, 1.0),
            card(6, "Peak Lesser", "Mountain", &["alps"], None, 0.2),
        ],
    )
    .await;
    // Reference Matterhorn (Item_2) so it is listed once in the referenced section, not duplicated
    // as a catalogue card; give it many old tags (high activity, oldest newest_at) and give
    // Newer Peak fewer, newer tags so `sort=recent` differs from `sort=activity`.
    let newer = referenced(&pool, "https://example.org/newer", "Newer Peak", "alps", 1).await;
    let older = referenced(
        &pool,
        "https://en.wikipedia.org/wiki/Item_2",
        "Matterhorn",
        "climbing",
        50,
    )
    .await;
    let unscored = referenced(
        &pool,
        "https://example.org/unscored",
        "Unscored Peak",
        "alps",
        1,
    )
    .await;
    sqlx::query("UPDATE resource_score SET newest_at=now()-interval '1 day' WHERE resource_id=$1")
        .bind(&newer)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE resource_score SET newest_at=now()-interval '30 days' WHERE resource_id=$1",
    )
    .bind(&older)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM resource_score WHERE resource_id=$1")
        .bind(&unscored)
        .execute(&pool)
        .await
        .unwrap();

    let app = app(&pool, Config::default());
    // Without text: referenced first (newest_at desc, then unscored), then unreferenced cards (fame desc).
    let expected = [
        "Newer Peak",
        "Matterhorn",
        "Unscored Peak",
        "Peak Famous",
        "Mont Blanc",
        "Eiger",
        "Dufourspitze",
        "Peak Lesser",
    ];
    let page = common::get(&app, "/v1/search?sort=recent&limit=10").await;
    assert_eq!(names(&page), expected);
    // Cursors across the referenced -> catalogue boundary produce the exact same order.
    let mut paged = vec![];
    let mut path = "/v1/search?sort=recent&limit=2".to_string();
    loop {
        let p = common::get(&app, &path).await;
        paged.extend(names(&p));
        match p["cursor"].as_str() {
            Some(c) => {
                let enc: String = url::form_urlencoded::byte_serialize(c.as_bytes()).collect();
                path = format!("/v1/search?sort=recent&limit=2&cursor={enc}");
            }
            None => break,
        }
    }
    assert_eq!(paged, expected);

    // Facets include both referenced items and unreferenced catalogue cards.
    let faceted = common::get(&app, "/v1/search?sort=recent&facet=type,tags,host&limit=5").await;
    assert_eq!(names(&faceted), expected[..5]);
    let type_counts: std::collections::HashMap<String, i64> = faceted["facets"]["type"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["type"].as_str().unwrap().to_owned(),
                t["count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(type_counts.get("WebPage").copied(), Some(3));
    assert_eq!(type_counts.get("Mountain").copied(), Some(5));
    let tag_counts: std::collections::HashMap<String, i64> = faceted["facets"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["label"].as_str().unwrap().to_owned(),
                t["count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(tag_counts.get("alps").copied(), Some(7));
    assert_eq!(tag_counts.get("climbing").copied(), Some(1));
    let host_counts: std::collections::HashMap<String, i64> = faceted["facets"]["host"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["host"].as_str().unwrap().to_owned(),
                h["count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(host_counts.get("en.wikipedia.org").copied(), Some(6));
    assert_eq!(host_counts.get("example.org").copied(), Some(2));

    // `collapse=group` keeps the same 8 distinct units (no duplicate for Matterhorn).
    assert_eq!(
        names(&common::get(&app, "/v1/search?sort=recent&collapse=group&limit=10").await),
        expected
    );

    // With text (`q=peak&sort=recent`): referenced items matching `peak` come before matching
    // unreferenced catalogue cards, even when a catalogue card has fame 1.0 and a referenced item is
    // unscored (`newest_at` NULL); a tight `text_candidates` cap keeps both referenced items and the
    // highest-fame catalogue card via `TextOrder::Recent`.
    let text_page = common::get(&app, "/v1/search?q=peak&sort=recent&limit=10").await;
    assert_eq!(
        names(&text_page),
        ["Newer Peak", "Unscored Peak", "Peak Famous", "Peak Lesser"]
    );
    let mut capped_cfg = Config::default();
    capped_cfg.search.text_candidates = 3;
    let capped_app = self::app(&pool, capped_cfg);
    let capped_page = common::get(&capped_app, "/v1/search?q=peak&sort=recent&limit=10").await;
    assert_eq!(
        names(&capped_page),
        ["Newer Peak", "Unscored Peak", "Peak Famous"]
    );

    // Filters that require references still exclude unreferenced catalogue cards.
    for path in [
        "/v1/search?sort=recent&referenced=true&limit=10",
        "/v1/search?q=peak&sort=recent&referenced=true&limit=10",
        "/v1/search?sort=trending&limit=10",
        &format!("/v1/search?sort=recent&author={}&limit=10", author(1)),
    ] {
        let res = common::get(&app, path).await;
        let ids: Vec<String> = items(&res)
            .iter()
            .filter_map(|i| i["id"].as_str().map(str::to_owned))
            .collect();
        assert!(
            !ids.contains(&unit(1)) && !ids.contains(&unit(5)) && !ids.contains(&unit(6)),
            "{path}: {res}"
        );
    }
}

/// Unfiltered `q=""` `facet=type` returns full stored counts across all enabled catalogues (even
/// types ranked below `limits.search_text_candidates`), merges referenced resources without
/// double-counting referenced catalogue cards, respects `type`/`exclude_type`, and follows
/// catalogue writes once they are counted.
#[sqlx::test(migrations = "../../migrations")]
async fn unfiltered_facet_type_counts_cover_all_stored_catalogue_types(pool: PgPool) {
    use tower::ServiceExt;

    store::ensure_state(&pool, Catalogue::Wikidata)
        .await
        .unwrap();
    store::ensure_state(&pool, Catalogue::Musicbrainz)
        .await
        .unwrap();

    let mut wd_cards: Vec<Card> = (1..=25)
        .map(|n| {
            card(
                n,
                &format!("Podcast {n}"),
                "PodcastSeries",
                &[],
                None,
                0.95 - (n as f32) * 0.001,
            )
        })
        .collect();
    wd_cards.push(card(101, "Book One", "Book", &["rare"], None, 0.1));
    wd_cards.push(card(102, "Book Two", "Book", &[], None, 0.1));
    wd_cards.push(card(103, "Movie One", "Movie", &[], None, 0.05));
    import(&pool, Catalogue::Wikidata, &wd_cards).await;

    let mb_card = Card {
        source_id: "mb-track-1".into(),
        uri: "https://musicbrainz.org/recording/11111111-1111-1111-1111-111111111111".into(),
        r#type: "MusicRecording".into(),
        name: "Track One".into(),
        fame: 0.05,
        ..Card::default()
    };
    import(&pool, Catalogue::Musicbrainz, &[mb_card]).await;

    // Reference Book #1 (keeping type Book, linked via resource.catalogue_card) and Book #2
    // (overridden to WebPage, linked via resource.catalogue_card), plus an unrelated referenced
    // SoftwareApplication.
    let book1_id = referenced(
        &pool,
        "https://en.wikipedia.org/wiki/Item_101",
        "Book One",
        "books",
        2,
    )
    .await;
    sqlx::query("UPDATE resource SET type='Book',type_path=ARRAY['Thing','CreativeWork','Book'],catalogue_card=(SELECT id FROM catalogue_card WHERE source_id='Q101') WHERE id=$1")
        .bind(&book1_id)
        .execute(&pool)
        .await
        .unwrap();
    let book2_id = referenced(
        &pool,
        "https://en.wikipedia.org/wiki/Item_102",
        "Book Two",
        "web",
        1,
    )
    .await;
    sqlx::query("UPDATE resource SET catalogue_card=(SELECT id FROM catalogue_card WHERE source_id='Q102') WHERE id=$1")
        .bind(&book2_id)
        .execute(&pool)
        .await
        .unwrap();
    let app_id = referenced(&pool, "https://example.org/app", "Example App", "tools", 1).await;
    sqlx::query("UPDATE resource SET type='SoftwareApplication',type_path=ARRAY['Thing','CreativeWork','SoftwareApplication'] WHERE id=$1")
        .bind(&app_id)
        .execute(&pool)
        .await
        .unwrap();

    let mut cfg = Config::default();
    cfg.search.text_candidates = 20;
    let state = AppState::new(pool.clone(), cfg).unwrap();
    let on: Vec<String> = Catalogue::ALL.map(|c| c.name().to_owned()).to_vec();
    state.type_counts.refresh(&pool, &on, None).await.unwrap();
    let router = api::router(state.clone());

    let type_map = |body: &Value| -> std::collections::BTreeMap<String, i64> {
        body["facets"]["type"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["type"].as_str().unwrap().to_owned(),
                    e["count"].as_i64().unwrap(),
                )
            })
            .collect()
    };

    for path in [
        "/v1/search?sort=activity&facet=type&limit=1",
        "/v1/search?sort=recent&facet=type&limit=1",
    ] {
        let body = common::get(&router, path).await;
        assert_eq!(items(&body).len(), 1, "{path}");
        let got = type_map(&body);
        assert_eq!(
            got.get("PodcastSeries").copied(),
            Some(25),
            "{path}: {got:?}"
        );
        assert_eq!(got.get("Book").copied(), Some(1), "{path}: {got:?}");
        assert_eq!(got.get("Movie").copied(), Some(1), "{path}: {got:?}");
        assert_eq!(
            got.get("MusicRecording").copied(),
            Some(1),
            "{path}: {got:?}"
        );
        assert_eq!(got.get("WebPage").copied(), Some(1), "{path}: {got:?}");
        assert_eq!(
            got.get("SoftwareApplication").copied(),
            Some(1),
            "{path}: {got:?}"
        );
    }

    // `type=` and `exclude_type=` filter the full stored counts too; for `type=Book,Movie`,
    // `Q102`'s referenced resource is `WebPage` (excluded by `type=Book,Movie`), so its underlying
    // `Book` card is listed and counted (`Book: 2`).
    let only_books_movies =
        common::get(&router, "/v1/search?type=Book,Movie&facet=type&limit=1").await;
    let filtered = type_map(&only_books_movies);
    assert_eq!(filtered.get("Book").copied(), Some(2), "{filtered:?}");
    assert_eq!(filtered.get("Movie").copied(), Some(1), "{filtered:?}");
    assert_eq!(filtered.len(), 2, "{filtered:?}");

    let no_podcasts = common::get(
        &router,
        "/v1/search?exclude_type=PodcastSeries&facet=type&limit=1",
    )
    .await;
    let excluded = type_map(&no_podcasts);
    assert!(!excluded.contains_key("PodcastSeries"), "{excluded:?}");
    assert_eq!(excluded.get("Book").copied(), Some(1), "{excluded:?}");
    assert_eq!(excluded.get("Movie").copied(), Some(1), "{excluded:?}");
    assert_eq!(
        excluded.get("MusicRecording").copied(),
        Some(1),
        "{excluded:?}"
    );

    // Intra-catalogue filters (`tags=rare`, `host=example.org`) use filtered counts, not
    // unfiltered catalogue totals.
    let tagged = common::get(&router, "/v1/search?tags=rare&facet=type&limit=1").await;
    let tagged_map = type_map(&tagged);
    assert_eq!(tagged_map.get("Book").copied(), Some(1), "{tagged_map:?}");
    assert_eq!(tagged_map.len(), 1, "{tagged_map:?}");

    let hosted = common::get(&router, "/v1/search?host=example.org&facet=type&limit=1").await;
    let hosted_map = type_map(&hosted);
    assert_eq!(
        hosted_map.get("SoftwareApplication").copied(),
        Some(1),
        "{hosted_map:?}"
    );
    assert_eq!(hosted_map.len(), 1, "{hosted_map:?}");

    // The ETag moves when a new upsert is counted.
    let send = |if_none_match: Option<&str>| {
        let router = router.clone();
        let if_none_match = if_none_match.map(str::to_owned);
        async move {
            let mut builder =
                axum::http::Request::builder().uri("/v1/search?sort=activity&facet=type&limit=1");
            if let Some(tag) = if_none_match {
                builder = builder.header(axum::http::header::IF_NONE_MATCH, tag);
            }
            let mut req = builder.body(axum::body::Body::empty()).unwrap();
            req.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.2:1234".parse::<std::net::SocketAddr>().unwrap(),
            ));
            router.oneshot(req).await.unwrap()
        }
    };
    let res1 = send(None).await;
    assert_eq!(res1.status(), axum::http::StatusCode::OK);
    let etag1 = res1
        .headers()
        .get(axum::http::header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    let res_304 = send(Some(&etag1)).await;
    assert_eq!(res_304.status(), axum::http::StatusCode::NOT_MODIFIED);

    store::upsert(
        &pool,
        Catalogue::Wikidata,
        1,
        &[card(104, "Event One", "Event", &[], None, 0.05)],
        None,
    )
    .await
    .unwrap();

    let uncounted = send(None).await.headers()[axum::http::header::ETAG].clone();
    state.type_counts.refresh(&pool, &on, None).await.unwrap();

    let res2 = send(Some(uncounted.to_str().unwrap())).await;
    assert_eq!(res2.status(), axum::http::StatusCode::OK);
    let etag2 = res2
        .headers()
        .get(axum::http::header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(etag1, etag2);

    let after = common::get(&router, "/v1/search?sort=activity&facet=type&limit=1").await;
    assert_eq!(type_map(&after).get("Event").copied(), Some(1), "{after}");
}

/// The counts of `facet=type` in `page`.
fn type_counts(page: &Value) -> std::collections::BTreeMap<String, i64> {
    page["facets"]["type"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["type"].as_str().unwrap().to_owned(),
                e["count"].as_i64().unwrap(),
            )
        })
        .collect()
}

/// A search never counts a catalogue's cards, whatever was written since the last count: none of
/// its card reads groups them.
#[sqlx::test(migrations = "../../migrations")]
async fn a_search_counts_no_catalogue_itself(pool: PgPool) {
    let cards: Vec<Card> = (1..=30)
        .map(|n| card(n, &format!("Book {n}"), "Book", &[], None, 0.5))
        .collect();
    let mut cfg = Config::default();
    cfg.search.text_candidates = 20;
    let router = app(&pool, cfg);
    for batch in cards.chunks(15) {
        store::ensure_state(&pool, Catalogue::Wikidata)
            .await
            .unwrap();
        import(&pool, Catalogue::Wikidata, batch).await;
        api::record_card_read_plans();
        common::get(&router, "/v1/search?facet=type&limit=1").await;
        let plans = api::card_read_plans();
        assert!(!plans.is_empty());
        for plan in plans {
            assert!(!plan.to_string().contains("\"Aggregate\""), "{plan}");
        }
    }
}

/// `facet=type` answers from the last finished counts of every catalogue that is on: until each
/// has some, it counts the cards the search lists; a count that fails (stopped at its timeout
/// here, behind a lock) keeps the ones before it.
#[sqlx::test(migrations = "../../migrations")]
async fn type_counts_are_the_last_finished_ones(pool: PgPool) {
    store::ensure_state(&pool, Catalogue::Wikidata)
        .await
        .unwrap();
    let mut cards: Vec<Card> = (1..=30)
        .map(|n| card(n, &format!("Book {n}"), "Book", &[], None, 0.5))
        .collect();
    cards.push(card(31, "Film", "Movie", &[], None, 0.1));
    import(&pool, Catalogue::Wikidata, &cards).await;
    let mut cfg = Config::default();
    cfg.search.text_candidates = 20;
    let state = AppState::new(pool.clone(), cfg).unwrap();
    let router = api::router(state.clone());
    let path = "/v1/search?facet=type&limit=1";
    let listed = std::collections::BTreeMap::from([("Book".to_owned(), 20)]);
    let stored =
        std::collections::BTreeMap::from([("Book".to_owned(), 30), ("Movie".to_owned(), 1)]);
    assert_eq!(type_counts(&common::get(&router, path).await), listed);
    let on: Vec<String> = Catalogue::ALL.map(|c| c.name().to_owned()).to_vec();
    let counts = &state.type_counts;
    // One catalogue without a finished count: the listed cards still.
    counts.refresh(&pool, &on[1..], None).await.unwrap();
    assert_eq!(type_counts(&common::get(&router, path).await), listed);
    counts.refresh(&pool, &on[..1], None).await.unwrap();
    assert_eq!(type_counts(&common::get(&router, path).await), stored);
    // A count that can't finish: the last finished ones stay.
    import(
        &pool,
        Catalogue::Wikidata,
        &[card(32, "Film Two", "Movie", &[], None, 0.1)],
    )
    .await;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE catalogue_card IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let cut = Some(std::time::Duration::from_millis(50));
    counts.refresh(&pool, &on, cut).await.unwrap_err();
    lock.rollback().await.unwrap();
    assert_eq!(type_counts(&common::get(&router, path).await), stored);
    counts.refresh(&pool, &on, None).await.unwrap();
    let page = common::get(&router, path).await;
    assert_eq!(type_counts(&page).get("Movie"), Some(&2), "{page}");
}

/// The daemon's task counts every catalogue that is on when it starts, records its pass, and
/// stops at the shutdown.
#[sqlx::test(migrations = "../../migrations")]
async fn the_counts_task_counts_at_start(pool: PgPool) {
    use pinakes_core::catalogue::counts;
    store::ensure_state(&pool, Catalogue::Osm).await.unwrap();
    import(
        &pool,
        Catalogue::Osm,
        &[card(1, "Bakery", "Bakery", &[], None, 0.5)],
    )
    .await;
    let on = vec!["osm".to_owned(), "wikidata".to_owned()];
    let held = std::sync::Arc::new(counts::TypeCounts::default());
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(counts::run(held.clone(), pool.clone(), on.clone(), stopped));
    let finished = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if let Some(finished) = held.finished(&on) {
                return finished;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*finished[0], [("Bakery".to_owned(), 1)]);
    assert!(finished[1].is_empty());
    stop.send(true).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(pinakes_core::telemetry::background_success("catalogue_counts") > 0);
}

/// `exclude_type` alone tries a single fame-ordered read per remaining catalogue before falling back
/// to per-type branches when fewer than `text_candidates` cards match.
#[sqlx::test(migrations = "../../migrations")]
async fn exclude_type_uses_single_per_catalogue_read_when_enough_cards_match(pool: PgPool) {
    store::ensure_state(&pool, Catalogue::Wikidata)
        .await
        .unwrap();

    let mut cards: Vec<Card> = (1..=10)
        .map(|n| card(n, &format!("Person {n}"), "Person", &[], None, 0.9))
        .collect();
    cards.extend((100..125).map(|n| card(n, &format!("Book {n}"), "Book", &[], None, 0.5)));
    cards.extend((200..210).map(|n| card(n, &format!("Movie {n}"), "Movie", &[], None, 0.4)));
    import(&pool, Catalogue::Wikidata, &cards).await;

    let mut cfg = Config::default();
    cfg.search.text_candidates = 20;
    let router = app(&pool, cfg);

    // Warm CATALOGUE_TYPES first so we count card-read queries only.
    let _ = common::get(&router, "/v1/search?exclude_type=Person&limit=10").await;

    api::record_card_read_plans();
    let res = common::get(&router, "/v1/search?exclude_type=Person&limit=10").await;
    let plans = api::card_read_plans();
    let found = names(&res);
    assert_eq!(found.len(), 10, "{found:?}");
    assert!(found.iter().all(|n| n.starts_with("Book")), "{found:?}");
    // Only the single per-catalogue `each` read hits `catalogue_card` (plus the `catalogue_state`
    // marks read; no fallback per-type `typed` query).
    let card_table_reads = plans
        .iter()
        .filter(|p| p.to_string().contains("catalogue_card"))
        .count();
    assert_eq!(
        card_table_reads, 1,
        "expected 1 catalogue_card read, got {card_table_reads} ({plans:?})"
    );
}

/// When the single per-catalogue `exclude_type` scan hits fewer than `text_candidates` matching
/// cards (e.g. many high-fame excluded cards at the top), it falls back to per-type branches.
#[sqlx::test(migrations = "../../migrations")]
async fn exclude_type_falls_back_to_typed_branches_when_scan_has_fewer_than_cap(pool: PgPool) {
    store::ensure_state(&pool, Catalogue::Wikidata)
        .await
        .unwrap();

    // scan_per_branch(cap=20, branches=1) = 400; put 500 excluded Person cards above 5 Mountains.
    let mut cards: Vec<Card> = (1..=500)
        .map(|n| card(n, &format!("Person {n}"), "Person", &[], None, 0.9))
        .collect();
    cards.extend((1000..1005).map(|n| card(n, &format!("Peak {n}"), "Mountain", &[], None, 0.1)));
    import(&pool, Catalogue::Wikidata, &cards).await;

    let mut cfg = Config::default();
    cfg.search.text_candidates = 20;
    let router = app(&pool, cfg);

    let res = common::get(&router, "/v1/search?exclude_type=Person&limit=20").await;
    let found = names(&res);
    assert_eq!(found.len(), 5, "{found:?}");
    assert!(found.iter().all(|n| n.starts_with("Peak")), "{found:?}");
}

/// A catalogue whose best known cards are all of an excluded type still lists its others, though
/// a lesser known catalogue's cards alone fill the read.
#[sqlx::test(migrations = "../../migrations")]
async fn exclude_type_lists_a_catalogue_whose_best_known_cards_are_excluded(pool: PgPool) {
    for catalogue in [Catalogue::Wikidata, Catalogue::Tranco] {
        store::ensure_state(&pool, catalogue).await.unwrap();
    }
    let mut cards: Vec<Card> = (1..=500)
        .map(|n| card(n, &format!("Person {n}"), "Person", &[], None, 0.95))
        .collect();
    cards.extend((1000..1005).map(|n| card(n, &format!("Peak {n}"), "Mountain", &[], None, 0.9)));
    import(&pool, Catalogue::Wikidata, &cards).await;
    let sites: Vec<Card> = (2000..2030)
        .map(|n| card(n, &format!("Site {n}"), "WebSite", &[], None, 0.1))
        .collect();
    import(&pool, Catalogue::Tranco, &sites).await;

    let mut cfg = Config::default();
    cfg.search.text_candidates = 20;
    let router = app(&pool, cfg);
    let res = common::get(&router, "/v1/search?exclude_type=Person&limit=10").await;
    let found = names(&res);
    let count = |kind: &str| found.iter().filter(|n| n.starts_with(kind)).count();
    assert_eq!((count("Peak"), count("Site")), (5, 5), "{found:?}");
}

/// A Nexus whose every viewer has `author` as the reach set.
async fn nexus_of_one(author: String) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/v1/user/{id}/reach-set",
        axum::routing::get(move || async move {
            axum::Json(serde_json::json!({"authors": [author], "truncated": false}))
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

/// Tags beside `exclude_type`, with `collapse`, `boost` and facets or without: when the labels
/// index's read looks at every card holding the tags, those are the whole answer, and neither the
/// catalogues' nor the let-in types' best known cards are looked at one by one.
#[sqlx::test(migrations = "../../migrations")]
async fn a_rare_label_beside_excluded_types_reads_its_holders_alone(pool: PgPool) {
    let mut types: Vec<String> = pinakes_core::model::subtypes(&["Thing".to_string()])
        .into_iter()
        .filter(|t| !["Person", "Thing", "MusicGroup", "MusicRecording"].contains(&t.as_str()))
        .collect();
    types.sort();
    types.truncate(80);
    // 80 types of 10 well known cards without the tags; little known, five bands and five
    // people with both tags, and five people with one of them.
    let mut cards: Vec<Card> = types
        .iter()
        .enumerate()
        .flat_map(|(i, t)| {
            (0..10).map(move |n| {
                let name = format!("Kind {i} {n}");
                card(1 + i * 10 + n, &name, t, &[], None, 0.5 + n as f32 / 100.0)
            })
        })
        .collect();
    let both = ["rock", "progressive-rock"];
    for n in 0..5 {
        let fame = 0.1 - n as f32 / 100.0;
        cards.push(card(
            2_000 + n,
            &format!("Band {n}"),
            "MusicGroup",
            &both,
            None,
            fame,
        ));
        cards.push(card(
            3_000 + n,
            &format!("Player {n}"),
            "Person",
            &both,
            None,
            fame,
        ));
        cards.push(card(
            4_000 + n,
            &format!("Rocker {n}"),
            "Person",
            &both[..1],
            None,
            fame,
        ));
    }
    import(&pool, Catalogue::Wikidata, &cards).await;
    let page = referenced(&pool, "https://example.org/prog", "Prog page", "rock", 1).await;
    let friend = author(7);
    for label in both {
        sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag',$3,'/pub/app/tags/'||$3,now())")
            .bind(&page)
            .bind(&friend)
            .bind(label)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let (nexus_url, nexus) = nexus_of_one(friend).await;
    let mut config = Config {
        nexus_url,
        nexus_reach_set: true,
        ..Config::default()
    };
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    let tagged = "tags=rock,progressive-rock&match=all&exclude_type=MusicGroup,MusicRecording";
    let boost = format!("boost=wot_2&viewer={}", author(9));
    let players: Vec<String> = std::iter::once("Prog page".to_owned())
        .chain((0..5).map(|n| format!("Player {n}")))
        .collect();
    let rockers: Vec<String> = (0..5).map(|n| format!("Rocker {n}")).collect();
    for (query, expected) in [
        (
            format!("{tagged}&sort=activity&{boost}&collapse=group&facet=type,tags"),
            players.clone(),
        ),
        (
            format!("{tagged}&{boost}&collapse=group&facet=type,tags"),
            players.clone(),
        ),
        (format!("{tagged}&collapse=group"), players.clone()),
        (format!("{tagged}&{boost}"), players.clone()),
        (format!("{tagged}&sort=recent"), players.clone()),
        (tagged.to_owned(), players.clone()),
        (
            "tags=rock,progressive-rock&match=all&type=Person&collapse=group".to_owned(),
            players[1..].to_vec(),
        ),
        (
            "tags=rock,progressive-rock&exclude_type=MusicGroup&collapse=group".to_owned(),
            // Any of the tags: the players and the rockers, equally known pair by pair.
            players[..1]
                .iter()
                .cloned()
                .chain((0..5).flat_map(|n| [players[n + 1].clone(), rockers[n].clone()]))
                .collect(),
        ),
    ] {
        let path = format!("/v1/search?limit=20&{query}");
        api::record_card_read_plans();
        let page = common::get(&app, &path).await;
        let read = card_heap_rows_read(&api::card_read_plans());
        let (mut found, mut expected) = (names(&page), expected);
        if query.starts_with("tags=rock,progressive-rock&exclude_type") {
            // Two cards of one fame come in their IDs' order.
            found.sort();
            expected.sort();
        }
        assert_eq!(found, expected, "{path}");
        // One probe of each of the 83 types (kept after the first search), the best known the
        // search reads first (40, once more where a page is not all visible to the index alone)
        // and the 15 cards holding a tag, never the best known of the catalogue (400) and of each
        // of the 81 types let in (400 in all).
        assert!(read <= 180, "{path}: {read} card rows read from the table");
    }
    // Without tags, the same search lists the best known of the types let in.
    let path = format!("/v1/search?limit=20&exclude_type=MusicGroup,MusicRecording&sort=activity&{boost}&collapse=group&facet=type,tags");
    let page = names(&common::get(&app, &path).await);
    assert_eq!(page.len(), 20, "{page:?}");
    assert_eq!(page[0], "Prog page");
    assert!(page[1..].iter().all(|n| n.ends_with(" 9")), "{page:?}");
    nexus.abort();
}

/// A label on more cards than the labels index's read looks at, nearly all of an excluded type:
/// its cards of the types let in, past the best known of their catalogue and behind the others in
/// the index, are still found among each type's best known.
#[sqlx::test(migrations = "../../migrations")]
async fn a_common_label_beside_excluded_types_still_reads_the_types_let_in(pool: PgPool) {
    // Written first, so the labels index gives them first: 1,000 songs with the label. Then 1,000
    // well known people without it, and 10 little known mountains with it.
    let mut cards: Vec<Card> = (0..1000)
        .map(|n| {
            card(
                10_000 + n,
                &format!("Song {n}"),
                "MusicRecording",
                &["common-tag"],
                None,
                0.3,
            )
        })
        .collect();
    cards.extend((0..1000).map(|n| card(n + 1, &format!("Person {n}"), "Person", &[], None, 0.9)));
    cards.extend((0..10).map(|n| {
        card(
            5_000 + n,
            &format!("Peak {n}"),
            "Mountain",
            &["common-tag"],
            None,
            0.01,
        )
    }));
    import(&pool, Catalogue::Wikidata, &cards).await;
    sqlx::query("ANALYZE catalogue_card")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    config.search.text_candidates = 20;
    let app = app(&pool, config);
    for path in [
        "/v1/search?tags=common-tag&exclude_type=MusicRecording&collapse=group&limit=20",
        "/v1/search?tags=common-tag&type=Mountain&limit=20",
    ] {
        let mut page = names(&common::get(&app, path).await);
        page.sort();
        let peaks: Vec<String> = (0..10).map(|n| format!("Peak {n}")).collect();
        assert_eq!(page, peaks, "{path}");
    }
}
