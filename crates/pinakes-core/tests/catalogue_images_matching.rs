//! Images and links of imported catalogues' cards (`catalogue::enrichment`): what the importers
//! keep for them, matching between catalogues, the open databases asked when a card is opened,
//! and what never happens: an unlicensed Commons file shown, an OpenStreetMap value outside its
//! own card, another service asked by a search.
use pinakes_core::{
    api::{self, AppState},
    catalogue::{enrichment, openalex, osm, store, wikidata, Card, Catalogue},
    config::Config,
    model::Point,
    resolver::egress::{Egress, FetchOptions, Fetched, Transport, ALLOWED_TYPES},
    search_index::SearchIndex,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

mod common;
use common::PublicDns;

const THUMB: &str = "https://upload.wikimedia.org/wikipedia/commons/thumb/a/a1/";
const GROUP: &str = "22222222-2222-4222-8222-222222222222";
const RELEASE: &str = "11111111-1111-4111-8111-111111111111";

/// The open databases: Commons (every file is free but `NonFree.jpg`), Wikidata's `items`, Open
/// Library, the Cover Art Archive, Apple's lookup and TMDB. Records each request.
#[derive(Default)]
struct Net {
    items: BTreeMap<&'static str, Value>,
    /// Every answer is a 503.
    down: Mutex<bool>,
    /// Every answer of this host is a 503.
    busy: Mutex<&'static str>,
    /// Commons answers 200 with an error of its API's: too many requests.
    limited: Mutex<bool>,
    slow: Option<Duration>,
    /// Wikidata refuses a request about more items than this.
    most: Option<usize>,
    seen: Mutex<Vec<String>>,
}
impl Net {
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
    fn to(&self, host: &str) -> usize {
        self.seen().iter().filter(|u| u.contains(host)).count()
    }
    fn answer(&self, url: &url::Url) -> (u16, Value) {
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        match (url.host_str().unwrap(), url.path()) {
            ("commons.wikimedia.org", "/w/api.php") if *self.limited.lock().unwrap() => (
                200,
                json!({"error": {"code": "ratelimited", "info": "You've exceeded your rate limit."}}),
            ),
            ("commons.wikimedia.org", "/w/api.php") => {
                let text = |v: &str| json!({"value": v, "source": "commons-desc-page"});
                let page = |title: &str| {
                    let file = title.trim_start_matches("File:").replace(' ', "_");
                    let meta = if file == "NonFree.jpg" {
                        json!({"NonFree": text("true"), "LicenseShortName": text("Fair use")})
                    } else {
                        json!({
                            "Artist": text("Photog"),
                            "LicenseShortName": text("CC BY-SA 4.0"),
                            "LicenseUrl": text("https://creativecommons.org/licenses/by-sa/4.0"),
                        })
                    };
                    json!({"ns": 6, "title": title, "imageinfo": [{
                        "url": format!("https://upload.wikimedia.org/wikipedia/commons/a/a1/{file}"),
                        "thumburl": format!("{THUMB}{file}/500px-{file}"),
                        "mime": "image/jpeg",
                        "descriptionurl": format!("https://commons.wikimedia.org/wiki/File:{file}"),
                        "extmetadata": meta,
                    }]})
                };
                let pages: Vec<Value> = query["titles"].split('|').map(page).collect();
                (200, json!({"query": {"pages": pages}}))
            }
            ("www.wikidata.org", "/w/api.php") => {
                let ids: Vec<&str> = query["ids"].split('|').collect();
                if self.most.is_some_and(|most| ids.len() > most) {
                    return (400, json!({}));
                }
                let entity = |id: &&str| {
                    let item = self.items.get(id).cloned();
                    (
                        (*id).to_owned(),
                        item.unwrap_or(json!({"id": id, "missing": ""})),
                    )
                };
                let entities: BTreeMap<String, Value> = ids.iter().map(entity).collect();
                (200, json!({"entities": entities}))
            }
            ("openlibrary.org", "/isbn/9780140328721.json") => (200, edition()),
            ("openlibrary.org", "/works/OL45804W.json") => (200, work()),
            // Many ISBNs, or many records, in one request.
            ("openlibrary.org", "/api/books") => {
                let known = [("9780140328721", edition()), ("9780465039128", code())];
                let known = known.into_iter().map(|(n, e)| (format!("ISBN:{n}"), e));
                let answer: BTreeMap<String, Value> = known
                    .filter(|(key, _)| query["bibkeys"].split(',').any(|asked| asked == key))
                    .map(|(key, edition)| (key, json!({"details": edition})))
                    .collect();
                (200, json!(answer))
            }
            // The book has two editions, the first not on Open Library; W2 was merged into it.
            ("api.openalex.org", "/works/W2170048845" | "/works/W2") => (
                200,
                json!({"id": "https://openalex.org/W2170048845", "ids": {
                    "openalex": "https://openalex.org/W2170048845", "mag": "2170048845",
                    "isbn": ["9780465039135", "046503912X"],
                }}),
            ),
            ("api.openalex.org", "/works/W3") => (
                200,
                json!({"id": "https://openalex.org/W3", "ids": {"openalex": "https://openalex.org/W3"}}),
            ),
            ("openlibrary.org", "/api/get_many") => {
                let known = BTreeMap::from([("/works/OL45804W", work())]);
                let keys: Vec<String> = serde_json::from_str(&query["keys"]).unwrap();
                let records: BTreeMap<_, _> = known
                    .into_iter()
                    .filter(|(k, _)| keys.iter().any(|asked| asked == k))
                    .collect();
                (200, json!({"status": "ok", "result": records}))
            }
            // Shows 77 and 78; no other.
            ("itunes.apple.com", "/lookup") => {
                let shows: Vec<Value> = query["id"]
                    .split(',')
                    .filter(|id| ["77", "78"].contains(id))
                    .map(|id| {
                        json!({
                            "kind": "podcast", "collectionId": id.parse::<u64>().unwrap(),
                            "artworkUrl600": "https://is1-ssl.mzstatic.com/image/thumb/600x600bb.jpg",
                            "collectionViewUrl": format!("https://podcasts.apple.com/us/podcast/a-show/id{id}"),
                        })
                    })
                    .collect();
                (200, json!({"resultCount": shows.len(), "results": shows}))
            }
            ("api.themoviedb.org", "/3/find/tt0133093") => (
                200,
                serde_json::from_slice(
                    &std::fs::read(format!(
                        "{}/tests/fixtures/media/tmdb/find-tt0133093.json",
                        env!("CARGO_MANIFEST_DIR")
                    ))
                    .unwrap(),
                )
                .unwrap(),
            ),
            _ => (404, json!({})),
        }
    }
}
#[async_trait::async_trait]
impl Transport for Net {
    /// Refuses, as the daemon's own does, an answer of a type the request does not admit.
    async fn get_with(
        &self,
        url: &url::Url,
        addresses: &[SocketAddr],
        options: &FetchOptions,
    ) -> anyhow::Result<Fetched> {
        let fetched = self.get(url, addresses).await?;
        let kind = fetched.content_type.as_str();
        anyhow::ensure!(
            fetched.status != 200
                || ALLOWED_TYPES.contains(&kind)
                || options.extra_types.contains(&kind),
            "content type is not allowed"
        );
        Ok(fetched)
    }
    async fn get(&self, url: &url::Url, _: &[SocketAddr]) -> anyhow::Result<Fetched> {
        self.seen.lock().unwrap().push(url.to_string());
        if let Some(wait) = self.slow {
            tokio::time::sleep(wait).await;
        }
        if *self.down.lock().unwrap() || url.host_str() == Some(*self.busy.lock().unwrap()) {
            return Ok(common::fetched(
                url.clone(),
                503,
                "text/plain".into(),
                vec![],
            ));
        }
        if url.path() == format!("/release-group/{GROUP}/front-500") {
            let mut cover = common::fetched(url.clone(), 307, "text/plain".into(), vec![]);
            cover.location = Some(format!(
                "https://archive.org/download/mbid-{RELEASE}/mbid-{RELEASE}-123_thumb500.jpg"
            ));
            return Ok(cover);
        }
        let (status, body) = self.answer(url);
        // As Apple serves its JSON.
        let kind = match url.host_str() {
            Some("itunes.apple.com") => "text/javascript",
            _ => "application/json",
        };
        Ok(common::fetched(
            url.clone(),
            status,
            kind.into(),
            body.to_string().into_bytes(),
        ))
    }
}

/// Open Library's records of an edition and its work.
fn edition() -> Value {
    json!({
        "key": "/books/OL7353617M", "title": "Fantastic Mr. Fox",
        "isbn_13": ["9780140328721"], "covers": [-1, 15152634],
        "works": [{"key": "/works/OL45804W"}],
    })
}
fn code() -> Value {
    json!({
        "key": "/books/OL6807502M", "title": "Code and other laws of cyberspace",
        "isbn_10": ["046503912X"], "covers": [7890861],
        "works": [{"key": "/works/OL6037025W"}],
    })
}
fn work() -> Value {
    json!({
        "key": "/works/OL45804W", "type": {"key": "/type/work"},
        "title": "Fantastic Mr. Fox", "covers": [6498519],
    })
}
fn claim(value: Value) -> Value {
    json!([{"rank": "normal", "mainsnak": {
        "snaktype": "value", "datatype": "external-id", "datavalue": {"value": value},
    }}])
}
/// An item with these claims and an English article.
fn item(id: &str, claims: &[(&str, &str)], article: &str) -> Value {
    let claims: BTreeMap<&str, Value> = claims.iter().map(|(p, v)| (*p, claim(json!(v)))).collect();
    let page = format!(
        "https://en.wikipedia.org/wiki/{}",
        article.replace(' ', "_")
    );
    json!({
        "type": "item", "id": id, "claims": claims,
        "sitelinks": {"enwiki": {"site": "enwiki", "title": article, "url": page}},
    })
}
/// `item` at a coordinate.
fn at(mut item: Value, latitude: f64, longitude: f64) -> Value {
    let globe = "http://www.wikidata.org/entity/Q2";
    let value = json!({"latitude": latitude, "longitude": longitude, "globe": globe});
    item["claims"]["P625"] = claim(value);
    item
}
fn plain(source_id: &str, uri: &str, kind: &str, keys: &[&str]) -> Card {
    Card {
        source_id: source_id.into(),
        uri: uri.into(),
        r#type: kind.into(),
        name: "Sample thing".into(),
        keys: keys.iter().map(|k| (*k).to_owned()).collect(),
        ..Card::default()
    }
}
fn with(mut card: Card, details: Value) -> Card {
    card.details = details.as_object().unwrap().clone();
    card
}
/// A place as the extract's importer makes it.
fn place(way: i64, more: &[(&'static str, &'static str)]) -> Card {
    let mut tags = vec![("name", "Eiffel Tower"), ("tourism", "attraction")];
    tags.extend(more);
    let tags = osm::place::tags(tags);
    let kept = osm::place::kept(&tags).unwrap();
    let point = Some(Point {
        lat: 48.8584,
        lon: 2.2945,
    });
    osm::place::card(
        "way",
        way,
        &tags,
        &kept,
        osm::place::Geometry { point, bbox: None },
    )
}
fn way(id: i64) -> String {
    format!("https://www.openstreetmap.org/way/{id}")
}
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
fn reader(config: &Config, net: &Arc<Net>) -> enrichment::Reader {
    let egress = Egress::with_backends(
        common::unpaced_egress_config(),
        Arc::new(PublicDns),
        net.clone(),
    );
    enrichment::Reader::new(egress, config)
}
/// The API as the daemon runs it, its image reads through `net`.
async fn app(pool: &PgPool, config: Config, net: &Arc<Net>) -> axum::Router {
    let reader = reader(&config, net);
    app_with(pool, config, reader).await
}
async fn app_with(pool: &PgPool, config: Config, reader: enrichment::Reader) -> axum::Router {
    let mut state = AppState::new(pool.clone(), config.clone()).unwrap();
    state.images = Some(reader);
    let index = SearchIndex::in_memory();
    index.set_catalogues(&config.catalogues.enabled_names());
    index.sync(pool).await.unwrap();
    state.search_index = index;
    api::router(state)
}
/// A wait long enough for every answer of `Net`.
fn patient() -> Config {
    let mut config = Config::default();
    config.api.catalogue_image_wait_ms = 5000;
    config
}
async fn get(app: &axum::Router, path: &str) -> Value {
    let (status, body) = common::get_from(app, "127.0.0.2:1234", path).await;
    assert_eq!(status, 200, "{path}: {body}");
    body
}
async fn post(app: &axum::Router, path: &str, body: Value) -> Value {
    let peer: SocketAddr = "127.0.0.2:1234".parse().unwrap();
    let request = axum::http::Request::post(path)
        .header("content-type", "application/json")
        .extension(axum::extract::ConnectInfo(peer))
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let answer = tower::ServiceExt::oneshot(app.clone(), request).await;
    let answer = answer.unwrap();
    assert_eq!(answer.status(), 200, "{path}");
    let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
    serde_json::from_slice(&body.unwrap()).unwrap()
}
async fn open(app: &axum::Router, uri: &str) -> Value {
    let uri: String = url::form_urlencoded::byte_serialize(uri.as_bytes()).collect();
    get(app, &format!("/v1/resources/by-uri?uri={uri}")).await
}
fn links(card: &Value) -> Vec<&str> {
    let rows = card["also_on"].as_array().unwrap();
    rows.iter().map(|l| l["uri"].as_str().unwrap()).collect()
}
async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM {sql}"))
        .fetch_one(pool)
        .await
        .unwrap()
}
/// Makes the resource one built from the catalogue card of its link.
async fn built_from_card(pool: &PgPool, id: &str) {
    sqlx::query("UPDATE resource r SET catalogue_card=c.id,doc=(r.doc-'image')||jsonb_build_object('catalogue',jsonb_build_object('catalogue',c.catalogue,'source_id',c.source_id,'hash','')) FROM catalogue_card c WHERE c.uri=r.uri AND r.id=$1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}
async fn due_now(pool: &PgPool) {
    sqlx::query("UPDATE catalogue_enrichment SET retry_at=now()-interval '1 second'")
        .execute(pool)
        .await
        .unwrap();
}

#[test]
fn importers_keep_what_images_and_matching_need() {
    let entity = json!({
        "type": "item", "id": "Q12345",
        "labels": {"en": {"language": "en", "value": "Test Book"}},
        "claims": {
            "P31": claim(json!({"id": "Q7725634"})),
            "P18": claim(json!("test book cover.jpg")),
            "P212": claim(json!("978-0-14-032872-1")),
            "P10283": claim(json!("W2100837269")),
            "P648": claim(json!("OL45804W")),
        },
        "sitelinks": {"enwiki": {"site": "enwiki", "title": "Test Book"}},
    })
    .to_string();
    let labels = HashMap::from([(7725634u32, Some(Box::from("Book")))]);
    let card = wikidata::entity::parse_entity(serde_json::from_str(&entity).unwrap(), &labels)
        .card
        .unwrap();
    assert_eq!(card.details["image_file"], "Test_book_cover.jpg");
    for key in [
        "openalex:W2100837269",
        "openlibrary:work:OL45804W",
        "isbn:9780140328721",
    ] {
        assert!(
            card.keys.contains(&key.to_owned()),
            "{key}: {:?}",
            card.keys
        );
    }

    let work = json!({
        "id": "https://openalex.org/W2100837269", "doi": "https://doi.org/10.1000/test",
        "display_name": "Sample Study", "type": "article", "cited_by_count": 100,
        "ids": {
            "wikidata": "https://www.wikidata.org/entity/Q12345",
            "isbn": ["0-14-032872-6", "9780140328721", "not one"],
        },
    })
    .to_string();
    let openalex::Read::Card(card) = openalex::work(work.as_bytes(), 10) else {
        panic!("no card");
    };
    // OpenAlex is no hub: another service's ID it names is data, not a key.
    assert_eq!(card.ids["wikidata"], ["Q12345"]);
    assert_eq!(card.ids["isbn"], ["9780140328721"]);
    assert!(!card
        .keys
        .iter()
        .any(|k| k.starts_with("wikidata:") || k.starts_with("isbn:")));

    // A place's own picture: a Commons file, by its name or its page; no category, no other site.
    let file = |key, value| place(1, &[(key, value)]).details.get("image_file").cloned();
    let page = "https://commons.wikimedia.org/wiki/File:Tour%20Eiffel.jpg?uselang=fr";
    for (key, value) in [
        ("wikimedia_commons", "File:Tour Eiffel.jpg"),
        ("image", page),
    ] {
        assert_eq!(file(key, value), Some(json!("Tour_Eiffel.jpg")), "{value}");
    }
    assert_eq!(file("wikimedia_commons", "Category:Eiffel Tower"), None);
    assert_eq!(file("image", "https://example.org/tower.jpg"), None);
}

/// A place shows its Commons picture with its credit, its article and its item's pages; a search
/// shows the same picture and asks nobody; and nothing of OpenStreetMap leaves its own card.
#[sqlx::test(migrations = "../../migrations")]
async fn a_place_takes_its_picture_and_nothing_of_it_is_stored_elsewhere(pool: PgPool) {
    import(
        &pool,
        Catalogue::Osm,
        &[place(
            5013364,
            &[
                ("wikidata", "Q243"),
                ("wikimedia_commons", "File:Tower.jpg"),
            ],
        )],
    )
    .await;
    let net = Arc::new(Net {
        items: BTreeMap::from([(
            "Q243",
            item(
                "Q243",
                &[("P18", "Item.jpg"), ("P10689", "5013364")],
                "Eiffel Tower",
            ),
        )]),
        ..Default::default()
    });
    let app = app(&pool, patient(), &net).await;
    let card = open(&app, &way(5013364)).await;
    assert_eq!(card["image"], format!("{THUMB}Tower.jpg/500px-Tower.jpg"));
    assert_eq!(card["credits"][0]["field"], "image", "{card}");
    assert_eq!(card["credits"][0]["provider"], "wikimedia_commons");
    assert_eq!(card["credits"][0]["license"], "CC-BY-SA-4.0");
    let article = "https://en.wikipedia.org/wiki/Eiffel_Tower";
    assert_eq!(
        links(&card).iter().filter(|u| **u == article).count(),
        1,
        "{card}"
    );
    for table in [
        "resource",
        "resource_key",
        "also_on_dirty",
        "catalogue_enrichment WHERE key LIKE 'osm:%'",
    ] {
        assert_eq!(count(&pool, table).await, 0, "{table}");
    }

    let asked = net.seen().len();
    let found = get(&app, "/v1/search?q=Eiffel").await;
    assert_eq!(found["items"][0]["image"], card["image"], "{found}");
    assert_eq!(found["items"][0]["credits"][0], card["credits"][0]);
    // Opened again: the answers are stored.
    assert_eq!(open(&app, &way(5013364)).await["image"], card["image"]);
    assert_eq!(net.seen().len(), asked, "{:?}", net.seen());
}

/// A tag alone doesn't make a place its item: the item must name it back, or name no object, lie
/// where the place is and be tagged on no other imported place.
#[sqlx::test(migrations = "../../migrations")]
async fn a_place_takes_only_its_own_item(pool: PgPool) {
    let tagged = |way, qid| place(way, &[("wikidata", qid)]);
    import(
        &pool,
        Catalogue::Osm,
        &[
            tagged(1, "Q1"),
            tagged(2, "Q2"),
            tagged(3, "Q3"),
            tagged(4, "Q3"),
            tagged(5, "Q5"),
            tagged(6, "Q6"),
            tagged(7, "Q7"),
            tagged(8, "Q8"),
        ],
    )
    .await;
    let image = |file| [("P18", file)];
    let net = Arc::new(Net {
        items: BTreeMap::from([
            ("Q1", at(item("Q1", &image("1.jpg"), "One"), 48.8585, 2.295)),
            // Names another object.
            (
                "Q2",
                at(
                    item("Q2", &[("P18", "2.jpg"), ("P10689", "99")], "Two"),
                    48.8585,
                    2.295,
                ),
            ),
            // On two of the places.
            (
                "Q3",
                at(item("Q3", &image("3.jpg"), "Three"), 48.8585, 2.295),
            ),
            // Names it back.
            (
                "Q5",
                item("Q5", &[("P18", "5.jpg"), ("P10689", "5")], "Five"),
            ),
            // A chain, or a person: it lies nowhere.
            ("Q6", item("Q6", &image("6.jpg"), "Six")),
            // Elsewhere.
            ("Q7", at(item("Q7", &image("7.jpg"), "Seven"), 48.9, 2.295)),
        ]),
        ..Default::default()
    });
    // An imported item that names two other ways: it has no `osm:` key, and is not way 8's.
    let mut two = with(
        plain(
            "Q8",
            "https://en.wikipedia.org/wiki/Eight",
            "Place",
            &["wikidata:Q8"],
        ),
        json!({"image_file": "8.jpg"}),
    );
    two.ids = serde_json::from_value(json!({"P10689": ["98", "99"]})).unwrap();
    two.point = Some(Point {
        lat: 48.8584,
        lon: 2.2945,
    });
    import(&pool, Catalogue::Wikidata, &[two]).await;
    let app = app(&pool, patient(), &net).await;
    for (id, own) in [
        (1, true),
        (2, false),
        (3, false),
        (4, false),
        (5, true),
        (6, false),
        (7, false),
        (8, false),
    ] {
        let card = open(&app, &way(id)).await;
        let image = own.then(|| format!("{THUMB}{id}.jpg/500px-{id}.jpg"));
        assert_eq!(card["image"].as_str(), image.as_deref(), "way {id}");
        assert_eq!(!links(&card).is_empty(), own, "way {id}: {card}");
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_file_that_is_not_free_is_never_shown_and_not_asked_about_again(pool: PgPool) {
    let uri = "https://en.wikipedia.org/wiki/Sample";
    let card = with(
        plain("Q9", uri, "Thing", &["wikidata:Q9"]),
        json!({"image_file": "NonFree.jpg"}),
    );
    import(&pool, Catalogue::Wikidata, &[card]).await;
    let net = Arc::new(Net {
        items: BTreeMap::from([("Q9", item("Q9", &[("P18", "NonFree.jpg")], "Sample"))]),
        ..Default::default()
    });
    let app = app(&pool, patient(), &net).await;
    assert!(open(&app, uri).await["image"].is_null());
    let missing = "catalogue_enrichment WHERE key='commons:NonFree.jpg' AND image IS NULL AND retry_at>now()+interval '6 days'";
    assert_eq!(count(&pool, missing).await, 1);
    let asked = net.seen().len();
    assert!(open(&app, uri).await["image"].is_null());
    assert_eq!(net.seen().len(), asked);
}

/// Cards of several catalogues that share an exact key lend each other their image and list each
/// other; a key two cards of one catalogue hold joins nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn catalogues_match_by_a_key_that_names_one_card_in_each(pool: PgPool) {
    let feed = "https://feeds.example.org/daily";
    let article = "https://en.wikipedia.org/wiki/The_Daily";
    let image = "https://cdn.example.org/daily.jpg";
    let podcast = |id: &str, uri: &str, key: &str| {
        with(
            plain(id, uri, "PodcastSeries", &[key]),
            json!({"card": {"image": image}}),
        )
    };
    import(
        &pool,
        Catalogue::Podcastindex,
        &[
            podcast("1", feed, "podcast:apple:5"),
            podcast("2", "https://feeds.example.org/a", "podcast:apple:6"),
            podcast("3", "https://feeds.example.org/b", "podcast:apple:6"),
        ],
    )
    .await;
    let drink = "https://en.wikipedia.org/wiki/Drink";
    import(
        &pool,
        Catalogue::Wikidata,
        &[
            plain("Q5", article, "PodcastSeries", &["podcast:apple:5"]),
            plain(
                "Q6",
                "https://en.wikipedia.org/wiki/Two",
                "PodcastSeries",
                &["podcast:apple:6"],
            ),
            plain("Q7", drink, "Product", &["gtin:03017620422003"]),
        ],
    )
    .await;
    // Its picture's licence asks for a credit another card would not carry.
    import(
        &pool,
        Catalogue::Openfoodfacts,
        &[with(
            plain(
                "3017620422003",
                "https://world.openfoodfacts.org/product/3017620422003",
                "Product",
                &["gtin:03017620422003"],
            ),
            json!({"card": {"image": "https://images.openfoodfacts.org/images/1.jpg"}}),
        )],
    )
    .await;
    let mut config = Config::default();
    config.api.catalogue_image_wait_ms = 0;
    let net = Arc::new(Net::default());
    let app = app(&pool, config, &net).await;

    let card = open(&app, article).await;
    assert_eq!(card["image"], image, "{card}");
    assert!(links(&card).contains(&feed), "{card}");
    assert_eq!(net.seen(), Vec::<String>::new(), "an image was there");
    assert!(links(&open(&app, feed).await).contains(&article));

    let two = open(&app, "https://en.wikipedia.org/wiki/Two").await;
    assert!(
        two["image"].is_null() && links(&two).is_empty(),
        "two feeds hold the key: {two}"
    );

    // An image that is a Wikimedia file names no licence: neither card shows it.
    sqlx::query("UPDATE catalogue_card SET details='{\"card\":{\"image\":\"https://upload.wikimedia.org/wikipedia/commons/a/ab/X.jpg\"}}' WHERE uri=$1")
        .bind(feed)
        .execute(&pool)
        .await
        .unwrap();
    assert!(open(&app, article).await["image"].is_null());

    // Nor one on the reader's own network.
    for private in ["https://127.0.0.1:8443/a.jpg", "https://printer/a.jpg"] {
        sqlx::query("UPDATE catalogue_card SET details=$2 WHERE uri=$1")
            .bind(feed)
            .bind(json!({"card": {"image": private}}))
            .execute(&pool)
            .await
            .unwrap();
        for uri in [article, feed] {
            assert!(open(&app, uri).await["image"].is_null(), "{uri}: {private}");
        }
    }

    // Once someone shared the feed, its entry is that link's, with its tags.
    let shared = common::save_card(&pool, feed, "PodcastSeries").await;
    let card = open(&app, article).await;
    let row = &card["also_on"][0];
    assert_eq!((&row["id"], &row["uri"]), (&json!(shared), &json!(feed)));

    let drink = open(&app, drink).await;
    assert!(drink["image"].is_null(), "{drink}");
    assert_eq!(
        links(&drink),
        ["https://world.openfoodfacts.org/product/3017620422003"]
    );
}

/// A key two cards of a catalogue hold names neither: nobody is asked about it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_key_two_cards_hold_is_not_asked_about(pool: PgPool) {
    let show = |id: &str, uri: &str, key: &str| plain(id, uri, "PodcastSeries", &[key]);
    import(
        &pool,
        Catalogue::Podcastindex,
        &[
            show("1", "https://feeds.example.org/a", "podcast:apple:77"),
            show("2", "https://feeds.example.org/b", "podcast:apple:77"),
        ],
    )
    .await;
    let net = Arc::new(Net::default());
    let app = app(&pool, patient(), &net).await;
    let card = open(&app, "https://feeds.example.org/a").await;
    assert!(card["image"].is_null(), "{card}");
    assert_eq!(net.seen(), Vec::<String>::new());
}

/// A film's poster shows while TMDB is on and its value is young; a search's ETag knows both.
#[sqlx::test(migrations = "../../migrations")]
async fn a_poster_ends_with_its_time_and_its_source(pool: PgPool) {
    let uri = "https://en.wikipedia.org/wiki/The_Matrix";
    import(
        &pool,
        Catalogue::Wikidata,
        &[plain("Q2", uri, "Movie", &["imdb:tt0133093"])],
    )
    .await;
    let mut on = patient();
    on.sections.set(
        "tmdb",
        json!({"api_key": "0123456789abcdef0123456789abcdef"}),
    );
    let net = Arc::new(Net::default());
    let with_tmdb = app(&pool, on, &net).await;
    assert!(open(&with_tmdb, uri).await["image"].is_string());
    let search = "/v1/search?q=Sample";
    let etag = |app: axum::Router| async move {
        use tower::ServiceExt;
        let mut request = axum::http::Request::get(search)
            .body(axum::body::Body::empty())
            .unwrap();
        let peer: SocketAddr = "127.0.0.2:1234".parse().unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        let response = app.oneshot(request).await.unwrap();
        response.headers()["etag"].to_str().unwrap().to_owned()
    };
    let first = etag(with_tmdb.clone()).await;
    assert_eq!(etag(with_tmdb.clone()).await, first);
    assert!(get(&with_tmdb, search).await["items"][0]["image"].is_string());

    let without = app(&pool, patient(), &net).await;
    assert!(get(&without, search).await["items"][0]["image"].is_null());
    assert_ne!(etag(without).await, first, "switched off");

    // TMDB no longer answers, and the value is past its time: hidden, then deleted.
    *net.down.lock().unwrap() = true;
    let young = "catalogue_enrichment WHERE expires_at BETWEEN now()+interval '59 days' AND now()+interval '60 days'";
    assert_eq!(count(&pool, young).await, 1);
    sqlx::query("UPDATE catalogue_enrichment SET expires_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    assert!(get(&with_tmdb, search).await["items"][0]["image"].is_null());
    // The same poster read again counts as a change: it was hidden.
    let hidden = etag(with_tmdb.clone()).await;
    sqlx::query("UPDATE catalogue_enrichment SET expires_at=now()+interval '60 days'")
        .execute(&pool)
        .await
        .unwrap();
    assert_ne!(etag(with_tmdb.clone()).await, hidden);
    sqlx::query("UPDATE catalogue_enrichment SET expires_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    let before = etag(with_tmdb.clone()).await;
    assert_eq!(enrichment::prune(&pool).await.unwrap(), 1);
    assert_ne!(etag(with_tmdb).await, before, "deleted");
}

/// Each kind's own database, for a card nobody shared and for one that is stored; the stored
/// resource itself stays as it was.
#[sqlx::test(migrations = "../../migrations")]
async fn books_albums_recordings_podcasts_and_films_ask_their_own_database(pool: PgPool) {
    let album = format!("https://musicbrainz.org/release-group/{GROUP}");
    let recording = "https://musicbrainz.org/recording/33333333-3333-4333-8333-333333333333";
    let book = "https://en.wikipedia.org/wiki/Fantastic_Mr_Fox";
    let film = "https://en.wikipedia.org/wiki/The_Matrix";
    let show = "https://en.wikipedia.org/wiki/A_Show";
    import(
        &pool,
        Catalogue::Musicbrainz,
        &[
            plain(
                &format!("release-group/{GROUP}"),
                &album,
                "MusicAlbum",
                &[&format!("mb:release-group:{GROUP}")],
            ),
            with(
                plain(
                    "recording/33333333-3333-4333-8333-333333333333",
                    recording,
                    "MusicRecording",
                    &["mb:recording:33333333-3333-4333-8333-333333333333"],
                ),
                json!({"release_group": GROUP}),
            ),
        ],
    )
    .await;
    import(
        &pool,
        Catalogue::Wikidata,
        &[
            plain("Q1", book, "Book", &["isbn:9780140328721"]),
            plain("Q2", film, "Movie", &["imdb:tt0133093"]),
            plain("Q3", show, "PodcastSeries", &["podcast:apple:77"]),
        ],
    )
    .await;
    let mut config = patient();
    config.sections.set(
        "tmdb",
        json!({"api_key": "0123456789abcdef0123456789abcdef"}),
    );
    let net = Arc::new(Net::default());
    let app = app(&pool, config, &net).await;

    let cover = format!("https://coverartarchive.org/release/{RELEASE}/front-500");
    for uri in [album.as_str(), recording] {
        let card = open(&app, uri).await;
        assert_eq!(card["image"], cover, "{card}");
        assert_eq!(card["credits"][0]["provider"], "cover_art_archive");
    }
    assert_eq!(
        net.to("coverartarchive.org"),
        1,
        "one answer for the release group"
    );
    assert_eq!(
        open(&app, book).await["image"],
        "https://covers.openlibrary.org/b/id/15152634-L.jpg"
    );
    assert_eq!(
        open(&app, show).await["image"],
        "https://is1-ssl.mzstatic.com/image/thumb/600x600bb.jpg"
    );
    let card = open(&app, film).await;
    assert!(
        card["image"]
            .as_str()
            .is_some_and(|u| u.starts_with("https://image.tmdb.org/")),
        "{card}"
    );
    assert!(card["credits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["field"] == "image" && c["provider"] == "tmdb"));

    // Shared: its resource is built from the card, and shows the same cover without holding it.
    let id = common::save_card(&pool, book, "Book").await;
    built_from_card(&pool, &id).await;
    let before: Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let card = get(&app, &format!("/v1/resources/{id}")).await;
    assert_eq!(
        card["image"], "https://covers.openlibrary.org/b/id/15152634-L.jpg",
        "{card}"
    );
    let after: Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before, after);
}

/// A book of OpenAlex names no ISBN in its catalogue: OpenAlex's record of it does, and the first
/// of those editions with a cover on Open Library gives the cover and the page. A work that was
/// merged into another, or has no ISBN, takes none; an article is not asked about.
#[sqlx::test(migrations = "../../migrations")]
async fn an_openalex_book_takes_the_cover_of_its_isbn_s_edition(pool: PgPool) {
    let page = |id: &str| format!("https://openalex.org/{id}");
    let works = ["W2170048845", "W2", "W3"].map(|id| {
        let key = format!("openalex:{id}");
        plain(id, &page(id), "Book", &[&key])
    });
    let article = plain("W4", &page("W4"), "ScholarlyArticle", &["openalex:W4"]);
    import(&pool, Catalogue::Openalex, &works).await;
    import(&pool, Catalogue::Openalex, std::slice::from_ref(&article)).await;
    let net = Arc::new(Net::default());
    let app = app(&pool, patient(), &net).await;
    let card = open(&app, &page("W2170048845")).await;
    assert_eq!(
        card["image"], "https://covers.openlibrary.org/b/id/7890861-L.jpg",
        "{card}"
    );
    assert!(
        links(&card).contains(&"https://openlibrary.org/books/OL6807502M"),
        "{card}"
    );
    for id in ["W2", "W3", "W4"] {
        let card = open(&app, &page(id)).await;
        assert!(card["image"].is_null(), "{card}");
        assert!(links(&card).is_empty(), "{card}");
    }
    assert_eq!(net.to("api.openalex.org"), 3, "{:?}", net.seen());
    assert_eq!(net.to("openlibrary.org"), 1, "{:?}", net.seen());
}

/// A database that is down is asked again later, after longer waits, and what it said before is
/// still shown.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_read_keeps_the_answer_before_it(pool: PgPool) {
    let uri = "https://en.wikipedia.org/wiki/Fantastic_Mr_Fox";
    import(
        &pool,
        Catalogue::Wikidata,
        &[plain("Q1", uri, "Book", &["isbn:9780140328721"])],
    )
    .await;
    let net = Arc::new(Net::default());
    let served = app(&pool, patient(), &net).await;
    *net.down.lock().unwrap() = true;
    assert!(open(&served, uri).await["image"].is_null());
    let failed = |n| format!("catalogue_enrichment WHERE failures={n} AND retry_at>now()");
    assert_eq!(count(&pool, &failed(1)).await, 1);
    let asked = net.seen().len();
    open(&served, uri).await;
    assert_eq!(net.seen().len(), asked, "not before its wait is over");

    // A new egress: the old one leaves the busy host alone for its retry-after.
    let served = app(&pool, patient(), &net).await;
    *net.down.lock().unwrap() = false;
    due_now(&pool).await;
    // A known answer that is due is asked again in the background: this read or a later one.
    let image = "https://covers.openlibrary.org/b/id/15152634-L.jpg";
    for _ in 0..100 {
        if open(&served, uri).await["image"] == image {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(open(&served, uri).await["image"], image);
    // Another, without the answers the last one keeps for a while.
    let served = app(&pool, patient(), &net).await;
    *net.down.lock().unwrap() = true;
    due_now(&pool).await;
    open(&served, uri).await;
    for _ in 0..100 {
        if count(&pool, &failed(1)).await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(count(&pool, &failed(1)).await, 1);
    assert_eq!(open(&served, uri).await["image"], image);

    // An image without a limit stays; an answer without one goes a month after it was due.
    sqlx::query("INSERT INTO catalogue_enrichment(key,retry_at,expires_at) VALUES('isbn:9780000000002',now(),now()),('isbn:9780000000019',now(),now()+interval '1 day')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(enrichment::prune(&pool).await.unwrap(), 1);
    assert_eq!(
        count(&pool, "catalogue_enrichment WHERE expires_at IS NULL").await,
        1
    );
}

/// A slow database holds the read no longer than its wait, is asked once for two readers, and
/// its answer shows on a later read.
#[sqlx::test(migrations = "../../migrations")]
async fn a_slow_answer_shows_on_a_later_read(pool: PgPool) {
    let uri = "https://en.wikipedia.org/wiki/Fantastic_Mr_Fox";
    import(
        &pool,
        Catalogue::Wikidata,
        &[plain("Q1", uri, "Book", &["isbn:9780140328721"])],
    )
    .await;
    let net = Arc::new(Net {
        slow: Some(Duration::from_millis(1500)),
        ..Default::default()
    });
    let mut config = Config::default();
    config.api.catalogue_image_wait_ms = 50;
    let app = app(&pool, config, &net).await;
    let start = std::time::Instant::now();
    let (one, two) = tokio::join!(open(&app, uri), open(&app, uri));
    assert!(one["image"].is_null() && two["image"].is_null());
    assert!(
        start.elapsed() < Duration::from_millis(1400),
        "{:?}",
        start.elapsed()
    );
    let mut shown = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        shown = !open(&app, uri).await["image"].is_null();
        if shown {
            break;
        }
    }
    assert!(shown);
    assert_eq!(net.seen().len(), 1, "{:?}", net.seen());
}

/// When the stored answers can't be read, a search still answers, and nobody keeps that page.
#[sqlx::test(migrations = "../../migrations")]
async fn a_search_answers_without_images_when_they_cannot_be_read(pool: PgPool) {
    use tower::ServiceExt;
    let uri = "https://en.wikipedia.org/wiki/Fantastic_Mr_Fox";
    import(
        &pool,
        Catalogue::Wikidata,
        &[plain("Q1", uri, "Book", &["isbn:9780140328721"])],
    )
    .await;
    let app = app(&pool, patient(), &Arc::new(Net::default())).await;
    let page = || async {
        let mut request = axum::http::Request::get("/v1/search?q=Sample")
            .body(axum::body::Body::empty())
            .unwrap();
        let peer: SocketAddr = "127.0.0.2:1234".parse().unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        app.clone().oneshot(request).await.unwrap()
    };
    assert!(page().await.headers().contains_key("etag"));
    sqlx::query("ALTER TABLE catalogue_enrichment RENAME TO gone")
        .execute(&pool)
        .await
        .unwrap();
    let answer = page().await;
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.headers()["cache-control"], "no-store");
    assert!(!answer.headers().contains_key("etag"));
}

/// With the catalogues off nothing is matched or asked, stored answers included.
#[sqlx::test(migrations = "../../migrations")]
async fn catalogues_off_change_nothing(pool: PgPool) {
    let uri = "https://en.wikipedia.org/wiki/Fantastic_Mr_Fox";
    import(
        &pool,
        Catalogue::Wikidata,
        &[plain("Q1", uri, "Book", &["isbn:9780140328721"])],
    )
    .await;
    let id = common::save_card(&pool, uri, "Book").await;
    built_from_card(&pool, &id).await;
    sqlx::query("INSERT INTO catalogue_enrichment(key,image,retry_at) VALUES('isbn:9780140328721','https://covers.openlibrary.org/b/id/1-L.jpg',now())")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = patient();
    config.catalogues.enabled = false;
    let net = Arc::new(Net::default());
    let app = app(&pool, config, &net).await;
    let card = open(&app, uri).await;
    assert!(card["image"].is_null(), "{card}");
    assert_eq!(net.seen(), Vec::<String>::new());
}

/// Every stored answer, without its times.
async fn answers(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "SELECT to_jsonb(e)-'retry_at'-'expires_at' FROM catalogue_enrichment e ORDER BY key",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}
/// `n` people, the best known first, each with a file and an item.
fn people(n: usize) -> (Vec<Card>, BTreeMap<&'static str, Value>) {
    let mut items = BTreeMap::new();
    let cards = (1..=n).map(|i| {
        let id: &'static str = Box::leak(format!("Q{i}").into_boxed_str());
        let file: &'static str = Box::leak(format!("P{i}.jpg").into_boxed_str());
        items.insert(id, item(id, &[("P18", file)], id));
        let uri = format!("https://en.wikipedia.org/wiki/{id}");
        let mut card = with(
            plain(id, &uri, "Person", &[&format!("wikidata:{id}")]),
            json!({"image_file": file}),
        );
        card.fame = 1.0 - i as f32 / 1000.0;
        card
    });
    (cards.collect(), items)
}
fn filling(cards: usize) -> Config {
    let mut config = patient();
    config.api.catalogue_image_fill = cards;
    config
}

/// The fill asks about the best known cards of each type, many in a request; a search then shows
/// their images, and a later start asks nothing again.
#[sqlx::test(migrations = "../../migrations")]
async fn the_best_known_cards_are_filled_in_few_requests(pool: PgPool) {
    let (mut cards, items) = people(120);
    cards.push(with(
        plain("Q900", "https://en.wikipedia.org/wiki/Q900", "Museum", &[]),
        json!({"image_file": "M.jpg"}),
    ));
    import(&pool, Catalogue::Wikidata, &cards).await;
    let show = "https://feeds.example.org/a";
    let show = plain("1", show, "PodcastSeries", &["podcast:apple:77"]);
    import(&pool, Catalogue::Podcastindex, &[show]).await;
    let net = Arc::new(Net {
        items,
        ..Default::default()
    });
    let config = filling(100);
    enrichment::fill::once(pool.clone(), reader(&config, &net))
        .await
        .unwrap();
    let images = "catalogue_enrichment WHERE image IS NOT NULL AND key LIKE";
    assert_eq!(count(&pool, &format!("{images} 'commons:P%'")).await, 100);
    assert_eq!(count(&pool, &format!("{images} 'wikidata:%'")).await, 100);
    assert_eq!(count(&pool, &format!("{images} 'commons:M.jpg'")).await, 1);
    assert_eq!(count(&pool, &format!("{images} '%P101.jpg'")).await, 0);
    let asked = net.seen().len();
    assert!(asked <= 7, "{asked}: {:?}", net.seen());
    // The files are asked about once, not for their items again.
    let files: usize = net
        .seen()
        .iter()
        .map(|u| u.matches("File%3AP").count())
        .sum();
    assert_eq!(files, 100);
    // Of the one catalogue no other test here fills: the gauges are the process's.
    let shows = pinakes_core::telemetry::catalogue_image_cards("podcastindex");
    assert_eq!(shows, [1, 1]);

    let found = {
        let app = app(&pool, config.clone(), &net).await;
        get(&app, "/v1/search?type=Person&limit=50").await
    };
    let rows = found["items"].as_array().unwrap();
    assert_eq!(rows.len(), 50);
    for row in rows {
        assert!(row["image"].is_string(), "{row}");
        assert_eq!(row["credits"][0]["license"], "CC-BY-SA-4.0", "{row}");
        assert!(!row["also_on"].as_array().unwrap().is_empty(), "{row}");
    }
    enrichment::fill::once(pool.clone(), reader(&config, &net))
        .await
        .unwrap();
    assert_eq!(net.seen().len(), asked, "a restart asks nothing again");
}

/// What the fill stores is what opening each card stores, whatever the source: many identifiers
/// in one request, or one.
#[sqlx::test(migrations = "../../migrations")]
async fn the_fill_stores_what_opening_the_cards_stores(pool: PgPool) {
    let page = |name: &str| format!("https://en.wikipedia.org/wiki/{name}");
    let mut film = plain("Q2", &page("The_Matrix"), "Movie", &["imdb:tt0133093"]);
    film.fame = 0.5;
    let cards = [
        plain("Q1", &page("Fox"), "Book", &["isbn:9780140328721"]),
        plain("Q11", &page("No_book"), "Book", &["isbn:9780000000019"]),
        plain(
            "Q12",
            &page("Fox_work"),
            "Book",
            &["openlibrary:work:OL45804W"],
        ),
        plain("Q13", &page("No_work"), "Book", &["openlibrary:work:OL1W"]),
        film,
        plain(
            "Q3",
            &page("A_Show"),
            "PodcastSeries",
            &["podcast:apple:77"],
        ),
        plain(
            "Q31",
            &page("B_Show"),
            "PodcastSeries",
            &["podcast:apple:78"],
        ),
        plain(
            "Q32",
            &page("C_Show"),
            "PodcastSeries",
            &["podcast:apple:79"],
        ),
        with(
            plain("Q4", &page("A_museum"), "Museum", &["wikidata:Q4"]),
            json!({"image_file": "NonFree.jpg"}),
        ),
        plain("Q5", &page("B_museum"), "Museum", &["wikidata:Q5"]),
        plain("Q6", &page("Gone"), "Museum", &["wikidata:Q6"]),
    ];
    import(&pool, Catalogue::Wikidata, &cards).await;
    let group = format!("mb:release-group:{GROUP}");
    let album = plain(
        &format!("release-group/{GROUP}"),
        &format!("https://musicbrainz.org/release-group/{GROUP}"),
        "MusicAlbum",
        &[&group],
    );
    import(&pool, Catalogue::Musicbrainz, std::slice::from_ref(&album)).await;
    let code = "https://openalex.org/W2170048845";
    let code = plain("W2170048845", code, "Book", &["openalex:W2170048845"]);
    import(&pool, Catalogue::Openalex, std::slice::from_ref(&code)).await;
    // A place that is its item, by the item's word, and a shop tagged with its chain.
    let tower = [("wikidata", "Q243"), ("wikimedia_commons", "File:T.jpg")];
    let places = [place(5013364, &tower), place(7, &[("wikidata", "Q5")])];
    import(&pool, Catalogue::Osm, &places).await;
    let tower = item("Q243", &[("P18", "I.jpg"), ("P10689", "5013364")], "Tower");
    let net = || {
        Arc::new(Net {
            items: BTreeMap::from([
                ("Q4", item("Q4", &[("P18", "NonFree.jpg")], "A museum")),
                ("Q5", item("Q5", &[("P18", "B.jpg")], "B museum")),
                ("Q243", tower.clone()),
            ]),
            ..Default::default()
        })
    };
    let mut config = filling(10);
    let key = json!({"api_key": "0123456789abcdef0123456789abcdef"});
    config.sections.set("tmdb", key);

    let opened = net();
    let app = app(&pool, config.clone(), &opened).await;
    for card in cards.iter().chain([&album, &code]).chain(&places) {
        open(&app, &card.uri).await;
    }
    let one_by_one = answers(&pool).await;
    assert!(one_by_one.len() >= 15, "{one_by_one:#?}");
    sqlx::query("TRUNCATE catalogue_enrichment")
        .execute(&pool)
        .await
        .unwrap();
    let filled = net();
    enrichment::fill::once(pool.clone(), reader(&config, &filled))
        .await
        .unwrap();
    let mut at_once = answers(&pool).await;
    // The files of items' images are kept too: each is asked about once.
    at_once.retain(|a| {
        one_by_one.iter().any(|b| b["key"] == a["key"])
            || a["key"] != "commons:B.jpg" && a["key"] != "commons:I.jpg"
    });
    assert_eq!(at_once, one_by_one);
    for host in ["openlibrary.org", "itunes.apple.com", "wikidata.org"] {
        assert!(
            filled.to(host) < opened.to(host),
            "{host}: {:?}",
            filled.seen()
        );
    }
    for table in ["resource", "resource_key", "also_on_dirty"] {
        assert_eq!(count(&pool, table).await, 0, "{table}");
    }
    assert_eq!(
        count(&pool, "catalogue_enrichment WHERE key LIKE 'osm:%'").await,
        0
    );
}

/// A search names the cards it showed without an image and waits for none of them; the fill asks
/// about those though it walks no catalogue, and about no other.
#[sqlx::test(migrations = "../../migrations")]
async fn cards_a_search_showed_are_filled(pool: PgPool) {
    let (cards, items) = people(5);
    import(&pool, Catalogue::Wikidata, &cards).await;
    let net = Arc::new(Net {
        items,
        ..Default::default()
    });
    let config = filling(0);
    let reader = reader(&config, &net);
    enrichment::fill::once(pool.clone(), reader.clone())
        .await
        .unwrap();
    let app = app_with(&pool, config, reader.clone()).await;
    for _ in 0..2 {
        let found = get(&app, "/v1/search?type=Person&limit=2").await;
        assert!(found["items"][0]["image"].is_null(), "{found}");
    }
    assert_eq!(net.seen(), Vec::<String>::new(), "a search asks nobody");
    enrichment::fill::once(pool.clone(), reader.clone())
        .await
        .unwrap();
    assert_eq!(
        count(&pool, "catalogue_enrichment WHERE key LIKE 'commons:%'").await,
        2
    );
    let found = get(&app, "/v1/search?type=Person&limit=3").await;
    let shown = |n: usize| found["items"][n]["image"].is_string();
    assert_eq!(
        [shown(0), shown(1), shown(2)],
        [true, true, false],
        "{found}"
    );
}

/// Opening a card nobody shared stores a row for its link; a search still lists the card with its
/// image and links, its own and a matched card's.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_someone_opened_keeps_its_image_and_links_in_a_search(pool: PgPool) {
    let (feed, article) = (
        "https://feeds.example.org/daily",
        "https://en.wikipedia.org/wiki/The_Daily",
    );
    let image = "https://cdn.example.org/daily.jpg";
    let show = |id: &str, uri: &str| plain(id, uri, "PodcastSeries", &["podcast:apple:5"]);
    let own = with(show("1", feed), json!({"card": {"image": image}}));
    import(&pool, Catalogue::Podcastindex, &[own]).await;
    import(&pool, Catalogue::Wikidata, &[show("Q5", article)]).await;
    let net = Arc::new(Net::default());
    let app = app(&pool, Config::default(), &net).await;
    // The two cards of one show are one row, the article's.
    let listed = || async {
        let found = get(&app, "/v1/search?type=PodcastSeries").await;
        assert_eq!(found["items"].as_array().unwrap().len(), 1, "{found}");
        let row = &found["items"][0];
        assert_eq!(
            (&row["uri"], &row["image"]),
            (&json!(article), &json!(image))
        );
        assert!(links(row).contains(&feed), "{row}");
    };
    listed().await;
    post(&app, "/v1/resolve", json!({"uri": article})).await;
    assert_eq!(count(&pool, "resource").await, 1);
    listed().await;
}

/// A lookup leaves its unshared cards without an image to the fill too, and asks nobody itself.
#[sqlx::test(migrations = "../../migrations")]
async fn cards_a_lookup_showed_are_filled(pool: PgPool) {
    let (cards, items) = people(3);
    import(&pool, Catalogue::Wikidata, &cards).await;
    let net = Arc::new(Net {
        items,
        ..Default::default()
    });
    let config = filling(0);
    let reader = reader(&config, &net);
    let app = app_with(&pool, config, reader.clone()).await;
    let lookup = || async {
        let uris = json!({"uris": [cards[0].uri, cards[1].uri]});
        let found = post(&app, "/v1/resources/lookup", uris).await;
        let shown = found.as_array().unwrap().iter();
        shown.map(|c| c["image"].is_string()).collect::<Vec<_>>()
    };
    assert_eq!(lookup().await, [false, false]);
    assert_eq!(net.seen(), Vec::<String>::new(), "a lookup asks nobody");
    enrichment::fill::once(pool.clone(), reader.clone())
        .await
        .unwrap();
    assert_eq!(lookup().await, [true, true]);
}

/// A card opened while the fill asks about it in a request that turns out to be too much asks
/// for itself, and shows its answer at once.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_opened_during_a_fill_that_fails_asks_for_itself(pool: PgPool) {
    let (mut cards, items) = people(12);
    // Items only.
    cards.iter_mut().for_each(|c| c.details.clear());
    import(&pool, Catalogue::Wikidata, &cards).await;
    let net = Arc::new(Net {
        items,
        most: Some(1),
        slow: Some(Duration::from_millis(600)),
        ..Default::default()
    });
    let config = filling(100);
    let reader = reader(&config, &net);
    let app = app_with(&pool, config, reader.clone()).await;
    let fill = tokio::spawn(enrichment::fill::once(pool.clone(), reader));
    // Its first request, about all twelve, is under way.
    while net.to("wikidata.org") == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let card = open(&app, &cards[11].uri).await;
    fill.abort();
    assert!(card["image"].is_string(), "{card}");
}

/// Commons says it is busy with an error in a 200 too: no answer about the file, for a card that
/// is opened and for the fill, which then leaves Commons alone.
#[sqlx::test(migrations = "../../migrations")]
async fn an_error_commons_answers_with_200_is_no_missing_image(pool: PgPool) {
    let (mut cards, _) = people(10);
    cards.iter_mut().for_each(|c| c.keys.clear());
    import(&pool, Catalogue::Wikidata, &cards).await;
    let net = Arc::new(Net::default());
    let config = filling(100);
    *net.limited.lock().unwrap() = true;
    enrichment::fill::once(pool.clone(), reader(&config, &net))
        .await
        .unwrap();
    assert_eq!(net.to("commons.wikimedia.org"), 1, "{:?}", net.seen());
    assert_eq!(count(&pool, "catalogue_enrichment").await, 0);

    let app = app(&pool, config, &net).await;
    assert!(open(&app, &cards[0].uri).await["image"].is_null());
    let failed = "catalogue_enrichment WHERE failures=1 AND retry_at<now()+interval '1 day'";
    assert_eq!(count(&pool, failed).await, 1);
    *net.limited.lock().unwrap() = false;
    // The error is kept a second at most, not the hour an answer is.
    for _ in 0..100 {
        due_now(&pool).await;
        if open(&app, &cards[0].uri).await["image"].is_string() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the image was not read again: {:?}", net.seen());
}

/// A request that is too much is asked again in halves; a service that is busy is asked once and
/// then left alone, its cards still open; a catalogue whose first import runs is not walked, and
/// with the catalogues off nobody is asked.
#[sqlx::test(migrations = "../../migrations")]
async fn the_fill_asks_for_less_or_waits(pool: PgPool) {
    let (cards, items) = people(12);
    import(&pool, Catalogue::Wikidata, &cards).await;
    let config = filling(100);
    let mut off = config.clone();
    off.catalogues.enabled = false;
    let net = Arc::new(Net {
        items,
        most: Some(3),
        ..Default::default()
    });
    let fill = |config: &Config| enrichment::fill::once(pool.clone(), reader(config, &net));
    fill(&off).await.unwrap();
    let first = "UPDATE catalogue_state SET last_import_at=";
    for (time, asked) in [("NULL", false), ("now()", true)] {
        sqlx::query(&format!("{first}{time}"))
            .execute(&pool)
            .await
            .unwrap();
        *net.down.lock().unwrap() = true;
        fill(&config).await.unwrap();
        assert_eq!(
            net.to("wikidata.org"),
            usize::from(asked),
            "{:?}",
            net.seen()
        );
        assert_eq!(net.to("commons.wikimedia.org"), usize::from(asked));
    }
    assert_eq!(count(&pool, "catalogue_enrichment").await, 0);
    *net.down.lock().unwrap() = false;
    fill(&config).await.unwrap();
    let items = "catalogue_enrichment WHERE key LIKE 'wikidata:%' AND image IS NOT NULL";
    assert_eq!(count(&pool, items).await, 12);
    assert_eq!(
        count(&pool, "catalogue_enrichment WHERE failures>0").await,
        0
    );
}

/// The state row of a full import of Wikidata as its runner leaves it.
async fn wikidata_import(pool: &PgPool, state: &str) {
    let set =
        "UPDATE catalogue_state SET run=NULL,phase='idle',waiting=NULL WHERE catalogue='wikidata'";
    let to = format!("UPDATE catalogue_state SET {state} WHERE catalogue='wikidata'");
    for statement in [set, &to] {
        sqlx::query(statement).execute(pool).await.unwrap();
    }
}
const IMPORTING: &str = "run='import',phase='import'";
/// Items answered about, and items asked about and stored without an answer.
async fn items_filled(pool: &PgPool) -> [i64; 2] {
    let items = "catalogue_enrichment WHERE key LIKE 'wikidata:%'";
    [
        count(pool, &format!("{items} AND image IS NOT NULL")).await,
        count(pool, items).await,
    ]
}

/// While Wikidata's import runs the fill asks Wikidata nothing, and the others and opened cards'
/// reads as ever; once it has ended, however it did, the same fill comes back to the cards.
#[sqlx::test(migrations = "../../migrations")]
async fn the_fill_leaves_wikidata_to_its_import(pool: PgPool) {
    let (mut cards, items) = people(4);
    // One with an item only.
    cards[3].details.clear();
    import(&pool, Catalogue::Wikidata, &cards).await;
    let config = filling(100);
    for ended in [
        // Finished or abandoned; failed, until it is tried again; and one that waits.
        "phase='idle'",
        "run='import',phase='failed',last_error='api'",
        "run='import',phase='import',waiting='free disk: short'",
    ] {
        sqlx::query("TRUNCATE catalogue_enrichment")
            .execute(&pool)
            .await
            .unwrap();
        let net = Arc::new(Net {
            items: items.clone(),
            ..Default::default()
        });
        wikidata_import(&pool, IMPORTING).await;
        let app = app(&pool, config.clone(), &net).await;
        let between = async {
            assert_eq!(net.to("wikidata.org"), 0, "{:?}", net.seen());
            assert_eq!(items_filled(&pool).await, [0, 0]);
            let files = "catalogue_enrichment WHERE key LIKE 'commons:%' AND image IS NOT NULL";
            assert_eq!(count(&pool, files).await, 3);
            let card = open(&app, &cards[3].uri).await;
            assert!(card["image"].is_string(), "{card}");
            assert_eq!(net.to("wikidata.org"), 1, "{:?}", net.seen());
            wikidata_import(&pool, ended).await;
        };
        enrichment::fill::twice(pool.clone(), reader(&config, &net), between)
            .await
            .unwrap();
        assert_eq!(items_filled(&pool).await, [4, 4], "{ended}");
        assert_eq!(net.to("wikidata.org"), 2, "{ended}: {:?}", net.seen());
    }
}

/// While Wikidata's first import runs, a card's questions that come after the one to Wikidata are
/// asked: an artist has the picture its item's card names, and its item is asked about later.
#[sqlx::test(migrations = "../../migrations")]
async fn a_question_after_wikidata_s_does_not_wait_for_its_import(pool: PgPool) {
    let (cards, items) = people(1);
    import(&pool, Catalogue::Wikidata, &cards).await;
    let artist = plain(
        &format!("artist/{GROUP}"),
        &format!("https://musicbrainz.org/artist/{GROUP}"),
        "MusicGroup",
        &["wikidata:Q1"],
    );
    import(&pool, Catalogue::Musicbrainz, &[artist]).await;
    wikidata_import(&pool, &format!("{IMPORTING},last_import_at=NULL")).await;
    let net = Arc::new(Net {
        items,
        ..Default::default()
    });
    let between = async {
        assert_eq!(net.to("wikidata.org"), 0, "{:?}", net.seen());
        let file = "catalogue_enrichment WHERE key='commons:P1.jpg' AND image IS NOT NULL";
        assert_eq!(count(&pool, file).await, 1, "{:?}", net.seen());
        wikidata_import(&pool, "run='import',phase='failed'").await;
    };
    enrichment::fill::twice(pool.clone(), reader(&filling(10), &net), between)
        .await
        .unwrap();
    assert_eq!(items_filled(&pool).await, [1, 1]);
}

/// A card a search showed keeps its place for the end of Wikidata's import, though no walk comes
/// to it.
#[sqlx::test(migrations = "../../migrations")]
async fn cards_a_search_showed_wait_for_wikidata_s_import(pool: PgPool) {
    let (mut cards, items) = people(3);
    for card in &mut cards {
        card.details.clear();
    }
    import(&pool, Catalogue::Wikidata, &cards).await;
    wikidata_import(&pool, IMPORTING).await;
    let net = Arc::new(Net {
        items,
        ..Default::default()
    });
    let config = filling(0);
    let reader = reader(&config, &net);
    let app = app_with(&pool, config, reader.clone()).await;
    get(&app, "/v1/search?type=Person&limit=2").await;
    let between = async {
        assert_eq!(net.seen(), Vec::<String>::new());
        assert_eq!(items_filled(&pool).await, [0, 0]);
        wikidata_import(&pool, "phase='idle'").await;
    };
    enrichment::fill::twice(pool.clone(), reader, between)
        .await
        .unwrap();
    assert_eq!(items_filled(&pool).await, [2, 2]);
    assert_eq!(net.to("wikidata.org"), 1, "{:?}", net.seen());
}

/// A busy Commons is asked once, for one card's file or one item's too, and then left alone: a
/// file that went unread, or whose answer without an image is past its time, is not taken for one
/// that has none.
#[sqlx::test(migrations = "../../migrations")]
async fn the_fill_leaves_a_busy_commons_alone(pool: PgPool) {
    // A person with a file of their own, and one with an item only.
    let (mut cards, items) = people(2);
    cards[1].details.clear();
    import(&pool, Catalogue::Wikidata, &cards).await;
    let net = Arc::new(Net {
        items,
        ..Default::default()
    });
    let config = filling(10);
    let fill = || enrichment::fill::once(pool.clone(), reader(&config, &net));
    sqlx::query("INSERT INTO catalogue_enrichment(key,retry_at) VALUES('commons:P2.jpg',now())")
        .execute(&pool)
        .await
        .unwrap();
    *net.busy.lock().unwrap() = "commons.wikimedia.org";
    fill().await.unwrap();
    assert_eq!(net.to("commons.wikimedia.org"), 1, "{:?}", net.seen());
    assert_eq!(
        count(&pool, "catalogue_enrichment WHERE failures>0").await,
        0
    );
    // Asked again within the hour, not after a week.
    let soon = "catalogue_enrichment WHERE key='wikidata:Q2' AND image IS NULL AND retry_at<now()+interval '2 hours'";
    assert_eq!(count(&pool, soon).await, 1);

    *net.busy.lock().unwrap() = "";
    due_now(&pool).await;
    fill().await.unwrap();
    let images = "catalogue_enrichment WHERE image IS NOT NULL AND image_credit IS NOT NULL";
    assert_eq!(
        count(&pool, &format!("{images} AND key LIKE 'commons:%'")).await,
        2
    );
    assert_eq!(
        count(&pool, &format!("{images} AND key='wikidata:Q2'")).await,
        1
    );
}
