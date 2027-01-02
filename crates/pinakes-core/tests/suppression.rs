//! Suppression (`suppression`): an item the operator takes down leaves every read, stays down
//! whatever is imported, fetched or stored again, and comes back whole when it is lifted.
use axum::{body::Body, http::Request};
use http_body_util::BodyExt;
use pinakes_core::{
    api::{self, AppState},
    catalogue::{join, store, Card, Catalogue},
    config::{Config, QueueConfig},
    episodes::Episode,
    groups,
    model::{identity, Point, ResourceMeta, Stream},
    suppression::{self, Item, Named, Reason, Source},
};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::BTreeMap;
use tower::ServiceExt;
mod common;

const PAGE: &str = "https://pages.example.org/zeppelin";
const SPELLING: &str = "https://pages.example.org/zeppelin?utm_source=mail";
const OTHER: &str = "https://other.example.org/zeppelin";

fn id_of(uri: &str) -> String {
    identity(uri).unwrap().0
}
fn state(pool: &PgPool, config: Config) -> AppState {
    AppState::new(pool.clone(), config).unwrap()
}
fn app(pool: &PgPool) -> axum::Router {
    api::router(state(pool, Config::default()))
}
/// `method path` with a JSON body, each call as a client of its own: the status and the answer.
async fn call(app: &axum::Router, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    static PEER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let n = PEER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        format!("10.7.{}.{}:1", (n >> 8) & 255, n & 255)
            .parse::<std::net::SocketAddr>()
            .unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    // The operator's routes are in no document.
    if status == 200 && !path.starts_with("/v1/suppressions") && !path.ends_with("/document") {
        common::check_response(method, path.split('?').next().unwrap(), status, &value);
    }
    (status, value)
}
async fn read(app: &axum::Router, path: &str) -> (u16, Value) {
    call(app, "GET", path, None).await
}
/// `GET /v1/map/clusters`, one at a time: the route has few turns, shared by this binary's tests.
async fn cells(app: &axum::Router, zoom: u8) -> i64 {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let bbox = match zoom {
        0..=12 => "9.4,47.0,9.7,47.3",
        _ => "9.51,47.13,9.53,47.15",
    };
    let path = format!("/v1/map/clusters?bbox={bbox}&zoom={zoom}");
    let (status, page) = read(app, &path).await;
    assert_eq!(status, 200, "{page}");
    page["total"].as_i64().unwrap()
}
async fn suppress(pool: &PgPool, uri: &str) -> Item {
    let mut items = suppression::suppress(
        pool,
        &Named::Uri(uri.into()),
        Source::Operator,
        Reason::Copyright,
        false,
    )
    .await
    .unwrap();
    assert_eq!(items.len(), 1);
    items.remove(0)
}
async fn lift(pool: &PgPool, uri: &str) -> Item {
    suppression::lift(pool, &Named::Uri(uri.into()), Source::Operator)
        .await
        .unwrap()
        .expect("an order of the operator's")
}
async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}
async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}
/// A tagged, located page.
async fn page(pool: &PgPool, uri: &str, name: &str) -> String {
    let id = pinakes_core::store::ensure_resource(pool, uri)
        .await
        .unwrap();
    let mut doc = ResourceMeta::new(uri, "web", 86400);
    doc.set_type("Restaurant");
    doc.name = Some(name.into());
    doc.category = Some("amenity/restaurant".into());
    doc.location = Some(Point {
        lat: 47.14,
        lon: 9.52,
    });
    doc.location_source = Some(pinakes_core::model::LocationSource::Uri);
    pinakes_core::store::save_document(pool, &id, 0, &doc)
        .await
        .unwrap();
    tag(pool, &id).await;
    groups::reconcile(pool, &id, &Default::default()).await;
    id
}
/// The links `ids` put in one group by the operator.
async fn grouped(pool: &PgPool, ids: &[&String]) {
    let members = ids.iter().map(|id| groups::Member {
        resource_id: (*id).clone(),
        occurrence: None,
    });
    let group = groups::Curation {
        members: members.collect(),
    };
    groups::curate(pool, &"c".repeat(32), group, &Default::default())
        .await
        .unwrap();
}
async fn tag(pool: &PgPool, id: &str) {
    sqlx::query("UPDATE resource SET orphaned_at=NULL WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag','airship','/pub/app/tags/'||$1,now()) ON CONFLICT DO NOTHING")
        .bind(id)
        .bind(common::author(1))
        .execute(pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    pinakes_core::store::recompute_scores(&mut tx, &[id.to_owned()])
        .await
        .unwrap();
    tx.commit().await.unwrap();
}
fn card(n: usize, name: &str) -> Card {
    let uri = format!("https://en.wikipedia.org/wiki/Item_{n}");
    Card {
        source_id: format!("Q{n}"),
        keys: vec![format!("wikidata:Q{n}")],
        uri,
        r#type: "Restaurant".into(),
        name: name.into(),
        description: Some(format!("{name}, an item.")),
        labels: vec!["airship".into()],
        point: Some(Point {
            lat: 47.14,
            lon: 9.52,
        }),
        fame: 0.5,
        ..Card::default()
    }
}
async fn import(pool: &PgPool, generation: i64, cards: &[Card]) {
    store::upsert(pool, Catalogue::Wikidata, generation, cards, None)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE catalogue_state SET generation=$1,last_import_at=now() WHERE catalogue='wikidata'",
    )
    .bind(generation)
    .execute(pool)
    .await
    .unwrap();
}

/// Whether each read shows the item `uri` (its ID, or for a count or a status, more than the
/// `others` items of the test).
async fn shown(app: &axum::Router, uri: &str, others: i64) -> BTreeMap<String, bool> {
    let id = id_of(uri);
    let mut out = BTreeMap::new();
    for path in [
        "/v1/search?q=zeppelin",
        "/v1/search?tags=airship",
        "/v1/search?type=Restaurant",
        "/v1/search?sort=recent",
        "/v1/search?near=47.14,9.52&radius=500&sort=distance",
        "/v1/search?bbox=9.4,47.0,9.7,47.3",
    ] {
        let (status, page) = read(app, path).await;
        assert_eq!(status, 200, "{path}: {page}");
        let items = page["items"].as_array().unwrap();
        out.insert(path.to_owned(), items.iter().any(|i| i["id"] == id));
        assert_eq!(
            items.len() as i64 > others,
            items.iter().any(|i| i["id"] == id),
            "{path}: {page}"
        );
    }
    let (_, page) = read(app, "/v1/search?tags=airship&facet=type,tags,host,category").await;
    let facets = &page["facets"];
    let total = |name: &str, key: &str, value: &str| {
        facets[name]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f[key] == value)
            .map_or(0, |f| f["count"].as_i64().unwrap())
    };
    out.insert(
        "facet type".into(),
        total("type", "type", "Restaurant") > others,
    );
    let host = uri.split('/').nth(2).unwrap();
    out.insert("facet host".into(), total("host", "host", host) > 0);
    for zoom in [8, 16] {
        out.insert(format!("map zoom {zoom}"), cells(app, zoom).await > others);
    }
    for path in [
        format!("/v1/resources/{id}"),
        format!("/v1/resources/by-uri?uri={uri}"),
    ] {
        let (status, body) = read(app, &path).await;
        assert!([200, 451].contains(&status), "{path}: {status} {body}");
        if status == 451 {
            assert_eq!(
                body,
                json!({"error": "this item was taken down on this instance"})
            );
        }
        out.insert(path, status == 200);
    }
    for (what, body) in [
        ("ids", json!({"ids": [id]})),
        ("uris", json!({"uris": [uri]})),
    ] {
        let (status, cards) = call(app, "POST", "/v1/resources/lookup", Some(body)).await;
        assert_eq!(status, 200);
        out.insert(
            format!("lookup {what}"),
            !cards.as_array().unwrap().is_empty(),
        );
    }
    let (status, _) = call(app, "POST", "/v1/resolve", Some(json!({"uri": uri}))).await;
    assert!([200, 451].contains(&status), "resolve {status}");
    out.insert("resolve".into(), status == 200);
    out
}
fn all(reads: &BTreeMap<String, bool>, want: bool) {
    let wrong: Vec<_> = reads.iter().filter(|(_, shown)| **shown != want).collect();
    assert!(wrong.is_empty(), "shown should be {want}: {wrong:?}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_link_leaves_every_read_and_comes_back(pool: PgPool) {
    let id = page(&pool, PAGE, "Zeppelin").await;
    page(&pool, OTHER, "Zeppelin Bar").await;
    let app = app(&pool);
    let reads_of_id = ["episodes", "occurrences", "collections"];
    all(&shown(&app, PAGE, 1).await, true);
    let changes = json!({"uris": [PAGE]});
    let (_, before) = call(&app, "POST", "/v1/changes/lookup", Some(changes.clone())).await;
    assert_eq!(before["lines"].as_array().unwrap().len(), 1);
    for what in reads_of_id {
        let (status, body) = read(&app, &format!("/v1/resources/{id}/{what}")).await;
        assert_eq!(status, 200, "{what} {body}");
    }

    let item = suppress(&pool, PAGE).await;
    assert_eq!((item.id.as_str(), item.suppressed), (id.as_str(), true));
    all(&shown(&app, PAGE, 1).await, false);
    all(&shown(&app, OTHER, 0).await, true);
    for what in reads_of_id {
        let (status, _) = read(&app, &format!("/v1/resources/{id}/{what}")).await;
        assert_eq!(status, 451, "{what}");
    }
    let (_, hidden) = call(&app, "POST", "/v1/changes/lookup", Some(changes.clone())).await;
    assert_eq!(hidden["lines"], json!([]));
    // A spelling never stored is the same item.
    let (status, _) = read(&app, &format!("/v1/resources/by-uri?uri={SPELLING}")).await;
    assert_eq!(status, 451);
    // The operator still reads what is stored.
    let admin = api::admin_router(state(&pool, Config::default()));
    let (status, _) = read(&admin, &format!("/v1/resources/{id}/document")).await;
    assert_eq!(status, 200);

    let item = lift(&pool, PAGE).await;
    assert!(!item.suppressed);
    all(&shown(&app, PAGE, 1).await, true);
    let (_, after) = call(&app, "POST", "/v1/changes/lookup", Some(changes)).await;
    assert_eq!(after["lines"], before["lines"]);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM suppression_address").await,
        0
    );
}

/// A kept page is not answered 304 once an item it lists is down, or back.
#[sqlx::test(migrations = "../../migrations")]
async fn a_kept_search_page_is_read_again(pool: PgPool) {
    page(&pool, PAGE, "Zeppelin").await;
    let app = app(&pool);
    let etag = |known: Option<String>| {
        let app = app.clone();
        async move {
            let mut request = Request::builder().uri("/v1/search?tags=airship");
            if let Some(known) = known {
                request = request.header("if-none-match", known);
            }
            let mut request = request.body(Body::empty()).unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "10.8.0.1:1".parse::<std::net::SocketAddr>().unwrap(),
            ));
            let response = app.oneshot(request).await.unwrap();
            let tag = response.headers()["etag"].to_str().unwrap().to_owned();
            (response.status().as_u16(), tag)
        }
    };
    let (_, first) = etag(None).await;
    assert_eq!(etag(Some(first.clone())).await.0, 304);
    suppress(&pool, PAGE).await;
    let (status, second) = etag(Some(first)).await;
    assert_eq!(status, 200);
    assert_eq!(etag(Some(second.clone())).await.0, 304);
    lift(&pool, PAGE).await;
    assert_eq!(etag(Some(second)).await.0, 200);
}

/// Other cards stop naming the item: as a group member, a derived link, a guess, and in the
/// group's size, keys and members. The other members stay up, unless the group is asked for.
#[sqlx::test(migrations = "../../migrations")]
async fn other_cards_stop_naming_it(pool: PgPool) {
    let a = page(&pool, PAGE, "Zeppelin").await;
    let b = page(&pool, OTHER, "Zeppelin Bar").await;
    grouped(&pool, &[&a, &b]).await;
    exec(
        &pool,
        "INSERT INTO resource_group(unit_id,key) SELECT unit_id,'cite:one' FROM group_unit",
    )
    .await;
    let third = "https://third.example.org/zeppelin";
    let c = page(&pool, third, "Zeppelin Inn").await;
    // A source's link to the page, on a card of no group with it.
    sqlx::query("INSERT INTO derived_link(resource_id,link_id,uri,site,source,via,expires_at) VALUES($1,$2,$3,'Pages','wikidata','wikidata',now()+interval '1 day')")
        .bind(&c)
        .bind(&a)
        .bind(PAGE)
        .execute(&pool)
        .await
        .unwrap();
    let app = app(&pool);
    let also = |card: &Value| -> Vec<String> {
        card["also_on"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["uri"].as_str().unwrap().to_owned())
            .collect()
    };
    let get = |id: String| {
        let app = app.clone();
        async move { read(&app, &format!("/v1/resources/{id}")).await.1 }
    };
    let card = get(b.clone()).await;
    let group = card["group"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (also(&card), &card["group"]["size"]),
        (vec![PAGE.into()], &json!(2))
    );
    assert_eq!(also(&get(c.clone()).await), [PAGE]);
    let (_, whole) = read(&app, &format!("/v1/groups/{group}")).await;
    assert_eq!(whole["members"].as_array().unwrap().len(), 2);
    assert_eq!(whole["keys"], json!(["cite:one"]));

    suppress(&pool, PAGE).await;
    let card = get(b.clone()).await;
    assert_eq!(also(&card), Vec::<String>::new());
    assert_eq!(
        card["group"],
        Value::Null,
        "a group of one member shown is no hint"
    );
    assert_eq!(also(&get(c.clone()).await), Vec::<String>::new());
    let (_, page) = read(&app, "/v1/search?tags=airship&collapse=group").await;
    assert!(!page.to_string().contains(PAGE), "{page}");
    let (_, cards) = call(
        &app,
        "POST",
        "/v1/resources/lookup",
        Some(json!({"ids": [b, c]})),
    )
    .await;
    assert!(!cards.to_string().contains(PAGE), "{cards}");
    let (_, one) = read(&app, &format!("/v1/groups/{group}")).await;
    assert_eq!(one["members"].as_array().unwrap().len(), 1);
    assert_eq!(one["members"][0]["id"], b);
    assert_eq!(one["keys"], json!([]));

    // The whole group: each member an item of its own, and no group left to read.
    let items = suppression::suppress(
        &pool,
        &Named::Id(b.clone()),
        Source::Operator,
        Reason::Spam,
        true,
    )
    .await
    .unwrap();
    assert_eq!(items.len(), 2);
    assert!(items
        .iter()
        .all(|i| i.suppressed && i.orders[0].reason == "spam"));
    assert_eq!(read(&app, &format!("/v1/groups/{group}")).await.0, 404);
    // One lifted, the other stays down.
    lift(&pool, PAGE).await;
    assert_eq!(read(&app, &format!("/v1/resources/{a}")).await.0, 200);
    assert_eq!(read(&app, &format!("/v1/resources/{b}")).await.0, 451);
    lift(&pool, OTHER).await;
    let card = get(b).await;
    assert_eq!(
        (also(&card), &card["group"]["size"]),
        (vec![PAGE.into()], &json!(2))
    );
}

/// Two events that may be the same stop naming each other while one is down.
#[sqlx::test(migrations = "../../migrations")]
async fn a_guess_never_names_it(pool: PgPool) {
    let mut ids = vec![];
    for uri in [PAGE, OTHER] {
        let id = pinakes_core::store::ensure_resource(&pool, uri)
            .await
            .unwrap();
        let mut doc = ResourceMeta::new(uri, "web", 86400);
        doc.set_type("Event");
        doc.name = Some("Zeppelin meetup Vaduz".into());
        doc.start = Some(
            chrono::DateTime::from_timestamp((chrono::Utc::now().timestamp() / 60 + 3000) * 60, 0)
                .unwrap(),
        );
        doc.location = Some(Point {
            lat: 47.14,
            lon: 9.52,
        });
        doc.location_source = Some(pinakes_core::model::LocationSource::Uri);
        pinakes_core::store::save_document(&pool, &id, 0, &doc)
            .await
            .unwrap();
        tag(&pool, &id).await;
        ids.push(id);
    }
    let config = Config::default();
    pinakes_core::same_event::sweep(&pool, &config)
        .await
        .unwrap();
    while pinakes_core::same_event::drain(&pool, &config, 200)
        .await
        .unwrap()
        > 0
    {}
    let app = app(&pool);
    let path = format!("/v1/resources/{}", ids[1]);
    assert_eq!(
        common::maybe_same_ids(&read(&app, &path).await.1),
        [ids[0].as_str()]
    );
    suppress(&pool, PAGE).await;
    assert!(common::maybe_same_ids(&read(&app, &path).await.1).is_empty());
    lift(&pool, PAGE).await;
    assert_eq!(
        common::maybe_same_ids(&read(&app, &path).await.1),
        [ids[0].as_str()]
    );
}

/// Both rules together: in one group, and among event and recording matches, one member that is
/// down and one that was only previewed leave `also_on`, groups and both `maybe_same` hints while
/// a normal member stays.
#[sqlx::test(migrations = "../../migrations")]
async fn down_and_previewed_links_stay_out_of_other_cards_together(pool: PgPool) {
    use pinakes_core::{group_keys, same_event, same_recording};

    let doi = "10.5555/both-rules";
    let shown_uri = "doi:10.5555/both-rules";
    let peer_uri = "https://both.example.org/peer";
    let down_uri = "https://both.example.org/down";
    let draft_uri = "https://both.example.org/draft";

    let shown = pinakes_core::store::ensure_resource(&pool, shown_uri)
        .await
        .unwrap();
    let mut shown_doc = ResourceMeta::new(shown_uri, "doi", 86400);
    shown_doc.set_type("ScholarlyArticle");
    shown_doc.name = Some("Both rules paper".into());
    group_keys::add(&mut shown_doc, "doi", doi);
    for u in [peer_uri, down_uri, draft_uri] {
        group_keys::add(&mut shown_doc, "registry", u);
    }
    pinakes_core::store::save_document(&pool, &shown, 0, &shown_doc)
        .await
        .unwrap();
    tag(&pool, &shown).await;

    let mut group_ids = Vec::new();
    for (uri, tagged) in [(peer_uri, true), (down_uri, true), (draft_uri, false)] {
        let id = pinakes_core::store::ensure_resource(&pool, uri)
            .await
            .unwrap();
        let mut doc = ResourceMeta::new(uri, "web", 86400);
        doc.set_type("WebPage");
        doc.name = Some(format!("Page {uri}"));
        group_keys::add(&mut doc, "cites_doi", doi);
        pinakes_core::store::save_document(&pool, &id, 0, &doc)
            .await
            .unwrap();
        if tagged {
            tag(&pool, &id).await;
        }
        group_ids.push(id);
    }
    let (peer, down, draft) = (&group_ids[0], &group_ids[1], &group_ids[2]);
    let cfg = Default::default();
    for id in [&shown, peer, down, draft] {
        groups::reconcile(&pool, id, &cfg).await;
    }
    groups::drain(&pool, &cfg, 100).await.unwrap();
    let group: String = sqlx::query_scalar(
        "SELECT group_id FROM group_unit WHERE resource_id=$1 AND group_id IS NOT NULL",
    )
    .bind(&shown)
    .fetch_one(&pool)
    .await
    .unwrap();
    let member_count: i64 = sqlx::query_scalar("SELECT count(*) FROM group_unit WHERE group_id=$1")
        .bind(&group)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(member_count, 4);
    assert!(sqlx::query_scalar::<_, bool>("SELECT only_previewed($1)")
        .bind(draft)
        .fetch_one(&pool)
        .await
        .unwrap());

    // Event and recording matches (outside any group): normal, down, and only previewed.
    let start =
        chrono::DateTime::from_timestamp((chrono::Utc::now().timestamp() / 60 + 3000) * 60, 0)
            .unwrap();
    let mut ev_ids = Vec::new();
    for (suffix, tagged) in [
        ("shown", true),
        ("peer", true),
        ("down", true),
        ("draft", false),
    ] {
        let uri = format!("https://both.example.org/ev-{suffix}");
        let id = pinakes_core::store::ensure_resource(&pool, &uri)
            .await
            .unwrap();
        let mut doc = ResourceMeta::new(&uri, "web", 86400);
        doc.set_type("Event");
        doc.name = Some("Both Rules Meetup Vaduz".into());
        doc.start = Some(start);
        doc.location = Some(Point {
            lat: 47.14,
            lon: 9.52,
        });
        doc.location_source = Some(pinakes_core::model::LocationSource::Uri);
        pinakes_core::store::save_document(&pool, &id, 0, &doc)
            .await
            .unwrap();
        if tagged {
            tag(&pool, &id).await;
        }
        ev_ids.push(id);
    }
    let mut rec_ids = Vec::new();
    for (suffix, tagged) in [
        ("shown", true),
        ("peer", true),
        ("down", true),
        ("draft", false),
    ] {
        let uri = format!("https://both.example.org/rec-{suffix}");
        let id = pinakes_core::store::ensure_resource(&pool, &uri)
            .await
            .unwrap();
        let mut doc = ResourceMeta::new(&uri, "jsonld", 86400);
        doc.set_type("MusicRecording");
        doc.name = Some("Karma Police".into());
        doc.attributes.insert("artist".into(), "Radiohead".into());
        doc.attributes.insert("duration".into(), "PT4M22S".into());
        pinakes_core::store::save_document(&pool, &id, 0, &doc)
            .await
            .unwrap();
        if tagged {
            tag(&pool, &id).await;
        }
        rec_ids.push(id);
    }
    let config = Config::default();
    same_event::sweep(&pool, &config).await.unwrap();
    while same_event::drain(&pool, &config, 200).await.unwrap() > 0 {}
    while same_recording::drain(&pool, &config, 200).await.unwrap() > 0 {}

    suppress(&pool, down_uri).await;
    suppress(&pool, "https://both.example.org/ev-down").await;
    suppress(&pool, "https://both.example.org/rec-down").await;

    let app = app(&pool);
    let ids_in = |list: &Value| -> Vec<String> {
        list.as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["id"].as_str().map(str::to_owned))
            .collect()
    };
    let (_, card) = read(&app, &format!("/v1/resources/{shown}")).await;
    let (_, found) = read(&app, "/v1/search?tags=airship").await;
    let search_ids = ids_in(&found["items"]);
    assert!(
        !search_ids.contains(down) && !search_ids.contains(draft),
        "{found}"
    );
    let hit = found["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == shown.as_str())
        .unwrap();
    let (_, grp) = read(&app, &format!("/v1/groups/{group}")).await;
    let mut members = ids_in(&grp["members"]);
    members.sort();
    let mut expected_members = vec![shown.clone(), peer.clone()];
    expected_members.sort();
    let (_, ev_card) = read(&app, &format!("/v1/resources/{}", ev_ids[0])).await;
    let (_, rec_card) = read(&app, &format!("/v1/resources/{}", rec_ids[0])).await;
    let (sql_also, sql_grp, sql_ev, sql_rec): (Value, Value, Value, Value) = sqlx::query_as(
        "SELECT also_on($1,$1,8,true), group_hint($1), same_event_hint($2,ARRAY['Event'],10), same_recording_hint($3,10)",
    )
    .bind(&shown)
    .bind(&ev_ids[0])
    .bind(&rec_ids[0])
    .fetch_one(&pool)
    .await
    .unwrap();

    let only_peer = vec![peer.clone()];
    let only_ev_peer = vec![ev_ids[1].clone()];
    let only_rec_peer = vec![rec_ids[1].clone()];
    let maybe_ids = |c: &Value| {
        common::maybe_same_ids(c)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (
            ids_in(&card["also_on"]),
            card["group"]["size"].as_i64(),
            ids_in(&hit["also_on"]),
            hit["group"]["size"].as_i64(),
            members,
            maybe_ids(&ev_card),
            maybe_ids(&rec_card),
            ids_in(&sql_also),
            sql_grp["size"].as_i64(),
            ids_in(&sql_ev),
            ids_in(&sql_rec),
        ),
        (
            only_peer.clone(),
            Some(2),
            only_peer.clone(),
            Some(2),
            expected_members,
            only_ev_peer.clone(),
            only_rec_peer.clone(),
            only_peer,
            Some(2),
            only_ev_peer,
            only_rec_peer,
        ),
        "shown={shown} peer={peer} down={down} draft={draft} ev={ev_ids:?} rec={rec_ids:?}"
    );

    // The previewed card's own read still names the normal members, never the one that is down.
    let (_, own) = read(&app, &format!("/v1/resources/{draft}")).await;
    let mut own_also = ids_in(&own["also_on"]);
    own_also.sort();
    let mut own_expected = vec![shown.clone(), peer.clone()];
    own_expected.sort();
    assert_eq!(
        (own_also, own["group"]["size"].as_i64()),
        (own_expected, Some(3)),
        "{own}"
    );

    // A link that carries a credential and is taken down still answers 451 with Cache-Control: no-store.
    let secret_uri = "https://both.example.org/secret?token=SECRET";
    suppress(&pool, secret_uri).await;
    let encoded: String = url::form_urlencoded::byte_serialize(secret_uri.as_bytes()).collect();
    let mut request = Request::builder()
        .uri(format!("/v1/resources/by-uri?uri={encoded}"))
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "10.7.9.1:1".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), 451);
    assert_eq!(response.headers()["cache-control"], "no-store");
}

/// A catalogue card nobody shared leaves the same reads, the stored totals and the map cells, and
/// no re-import, new link, dropped catalogue or switch brings it back.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalogue_card_stays_down_across_imports(pool: PgPool) {
    let cards = [card(1, "Zeppelin"), card(2, "Zeppelin Bar")];
    import(&pool, 1, &cards).await;
    let app = app(&pool);
    // (A resolve would store it: that read is the last test's.)
    let reads = |others: i64| {
        let app = app.clone();
        async move {
            let mut reads = BTreeMap::new();
            let id = id_of("https://en.wikipedia.org/wiki/Item_1");
            for path in [
                "/v1/search?q=zeppelin",
                "/v1/search?tags=airship",
                "/v1/search?type=Restaurant",
                "/v1/search?near=47.14,9.52&radius=500",
            ] {
                let (_, page) = read(&app, path).await;
                let items = page["items"].as_array().unwrap();
                reads.insert(path.to_owned(), items.iter().any(|i| i["id"] == id));
                assert!(items.len() as i64 >= others, "{path}: {page}");
            }
            for zoom in [8, 16] {
                reads.insert(format!("map zoom {zoom}"), cells(&app, zoom).await > others);
            }
            for path in [
                format!("/v1/resources/{id}"),
                "/v1/resources/by-uri?uri=https://en.wikipedia.org/wiki/Item_1".to_owned(),
            ] {
                reads.insert(path.clone(), read(&app, &path).await.0 == 200);
            }
            let body = json!({"uris": ["https://en.wikipedia.org/wiki/Item_1"]});
            let (_, found) = call(&app, "POST", "/v1/resources/lookup", Some(body)).await;
            reads.insert("lookup".into(), found.to_string().contains(&id));
            reads
        }
    };
    let stored = "SELECT cards FROM catalogue_state WHERE catalogue='wikidata'";
    all(&reads(1).await, true);
    assert_eq!(count(&pool, stored).await, 2);

    suppress(&pool, "https://en.wikipedia.org/wiki/Item_1").await;
    all(&reads(1).await, false);
    assert_eq!(count(&pool, stored).await, 1);
    let (status, _) = read(
        &app,
        "/v1/resources/by-uri?uri=https://en.wikipedia.org/wiki/Item_1",
    )
    .await;
    assert_eq!(status, 451);

    // The same cards again, one changed, by an update and by full imports.
    import(&pool, 1, &cards).await;
    let mut changed = card(1, "Zeppelin Hall");
    import(&pool, 2, &[changed.clone(), cards[1].clone()]).await;
    store::finish_import(&pool, Catalogue::Wikidata, 2)
        .await
        .unwrap();
    all(&reads(1).await, false);
    // Under another link: held by its place in the catalogue. The link itself is not down: an
    // edit upstream takes nothing else down.
    changed.uri = "https://en.wikipedia.org/wiki/Item_1_moved".into();
    import(&pool, 3, &[changed.clone(), cards[1].clone()]).await;
    store::finish_import(&pool, Catalogue::Wikidata, 3)
        .await
        .unwrap();
    all(&reads(1).await, false);
    let (_, page) = read(&app, "/v1/search?q=zeppelin").await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(suppression::sweep(&pool).await.unwrap(), 0);
    let moved = "/v1/resources/by-uri?uri=https://en.wikipedia.org/wiki/Item_1_moved";
    assert_eq!(read(&app, moved).await.0, 404);
    changed.uri = "https://en.wikipedia.org/wiki/Item_1".into();
    import(&pool, 4, &[changed.clone(), cards[1].clone()]).await;
    all(&reads(1).await, false);
    // The catalogue dropped and imported anew.
    store::drop_catalogue(&pool, Catalogue::Wikidata, |_| {})
        .await
        .unwrap();
    assert_eq!(
        count(&pool, "SELECT count(*) FROM suppressed_card").await,
        0
    );
    import(&pool, 1, &[changed.clone(), cards[1].clone()]).await;
    all(&reads(1).await, false);
    assert_eq!(count(&pool, stored).await, 1);

    // Back, as the catalogue last gave it.
    lift(&pool, "https://en.wikipedia.org/wiki/Item_1").await;
    all(&reads(1).await, true);
    assert_eq!(count(&pool, stored).await, 2);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM suppressed_card").await,
        0
    );
    let (_, card) = read(
        &app,
        "/v1/resources/by-uri?uri=https://en.wikipedia.org/wiki/Item_1",
    )
    .await;
    assert_eq!(card["name"], "Zeppelin Hall");
}

/// Down while its catalogue is off, it is down once the catalogue is on.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalogue_that_is_off_holds_it_too(pool: PgPool) {
    import(&pool, 1, &[card(1, "Zeppelin")]).await;
    let mut off = Config::default();
    off.catalogues.wikidata.enabled = false;
    let router = api::router(state(&pool, off));
    let path = "/v1/resources/by-uri?uri=https://en.wikipedia.org/wiki/Item_1";
    assert_eq!(read(&router, path).await.0, 404);
    // By its ID: no link has it, the card's does.
    let id = id_of("https://en.wikipedia.org/wiki/Item_1");
    let items = suppression::suppress(
        &pool,
        &Named::Id(id),
        Source::Operator,
        Reason::Other,
        false,
    )
    .await
    .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(read(&router, path).await.0, 451);
    let on = app(&pool);
    assert_eq!(read(&on, path).await.0, 451);
    assert_eq!(
        read(&on, "/v1/search?q=zeppelin").await.1["items"],
        json!([])
    );
    // An ID nothing has names nothing.
    let none = Named::Id("0".repeat(32));
    let items = suppression::suppress(&pool, &none, Source::Operator, Reason::Other, false)
        .await
        .unwrap();
    assert!(items.is_empty());
}

/// A card its catalogue dropped while it was down is not put back.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_removed_upstream_is_not_put_back(pool: PgPool) {
    for by_update in [true, false] {
        import(&pool, 1, &[card(1, "Zeppelin"), card(2, "Zeppelin Bar")]).await;
        suppress(&pool, "https://en.wikipedia.org/wiki/Item_1").await;
        if by_update {
            store::remove(&pool, Catalogue::Wikidata, &["Q1".into()], None)
                .await
                .unwrap();
        } else {
            import(&pool, 2, &[card(2, "Zeppelin Bar")]).await;
            store::finish_import(&pool, Catalogue::Wikidata, 2)
                .await
                .unwrap();
        }
        lift(&pool, "https://en.wikipedia.org/wiki/Item_1").await;
        assert_eq!(count(&pool, "SELECT count(*) FROM catalogue_card").await, 1);
        assert_eq!(
            count(&pool, "SELECT count(*) FROM suppressed_card").await,
            0
        );
        store::drop_catalogue(&pool, Catalogue::Wikidata, |_| {})
            .await
            .unwrap();
    }
}

/// A shared link and the catalogue card it is built from are one item, with the other links built
/// from that card: they show the same card.
#[sqlx::test(migrations = "../../migrations")]
async fn a_shared_link_and_its_catalogue_card_are_one_item(pool: PgPool) {
    let mut one = card(1, "Zeppelin");
    let shared = "https://shared.example.org/zeppelin";
    one.keys
        .push(pinakes_core::catalogue::link_key(shared).unwrap());
    import(&pool, 1, &[one.clone(), card(2, "Zeppelin Bar")]).await;
    let cfg = QueueConfig {
        catalogues: join::joinable(&Default::default()),
        ..Default::default()
    };
    let mut ids = vec![];
    for uri in [&one.uri, shared] {
        let id = pinakes_core::store::ensure_resource(&pool, uri)
            .await
            .unwrap();
        tag(&pool, &id).await;
        ids.push(id);
    }
    assert_eq!(join::referenced(&pool, &cfg, &ids).await, 2);
    let app = app(&pool);
    let named = |page: &Value| page["items"].as_array().unwrap().len();
    assert_eq!(named(&read(&app, "/v1/search?q=zeppelin").await.1), 3);

    let item = suppress(&pool, shared).await;
    assert_eq!(item.uris, [one.uri.as_str(), shared]);
    while join::drain(&pool, &cfg, 100).await.unwrap() > 0 {}
    assert_eq!(named(&read(&app, "/v1/search?q=zeppelin").await.1), 1);
    for id in &ids {
        assert_eq!(read(&app, &format!("/v1/resources/{id}")).await.0, 451);
    }
    // Every write of the rows leaves them down and out of the queue.
    import(&pool, 2, &[one.clone()]).await;
    join::referenced(&pool, &cfg, &ids).await;
    while join::drain(&pool, &cfg, 100).await.unwrap() > 0 {}
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM resource WHERE suppressed AND next_attempt_at='infinity'"
        )
        .await,
        2
    );
    assert_eq!(named(&read(&app, "/v1/search?q=zeppelin").await.1), 1);

    lift(&pool, shared).await;
    while join::drain(&pool, &cfg, 100).await.unwrap() > 0 {}
    assert_eq!(named(&read(&app, "/v1/search?q=zeppelin").await.1), 3);
    for id in &ids {
        let (status, card) = read(&app, &format!("/v1/resources/{id}")).await;
        assert_eq!((status, &card["name"]), (200, &json!("Zeppelin")));
    }
}

/// A link that is down is not fetched, whatever asks for it, and one deleted and made again is
/// down again. Lifted, it is due at once.
#[sqlx::test(migrations = "../../migrations")]
async fn it_is_not_fetched_and_a_new_row_is_down_again(pool: PgPool) {
    let id = page(&pool, PAGE, "Zeppelin").await;
    exec(
        &pool,
        "UPDATE resource SET resolver='web',next_attempt_at=now()-interval '1 day'",
    )
    .await;
    suppress(&pool, PAGE).await;
    let claimed = || async {
        pinakes_core::queue::claim(&pool, "web", &Default::default())
            .await
            .unwrap()
            .map(|j| j.id)
    };
    assert_eq!(claimed().await, None);
    pinakes_core::queue::reextract(&pool, &["web".into()])
        .await
        .unwrap();
    pinakes_core::store::expedite(&pool, std::slice::from_ref(&id))
        .await
        .unwrap();
    assert_eq!(claimed().await, None);
    // A read that was running when the order came saves what it read: still down.
    let mut doc = ResourceMeta::new(PAGE, "web", 0);
    doc.name = Some("Zeppelin again".into());
    pinakes_core::store::save_document(&pool, &id, 0, &doc)
        .await
        .unwrap();
    assert_eq!(claimed().await, None);
    let app = app(&pool);
    assert_eq!(
        read(&app, "/v1/search?q=zeppelin").await.1["items"],
        json!([])
    );

    exec(&pool, "DELETE FROM reference; DELETE FROM resource").await;
    assert_eq!(read(&app, &format!("/v1/resources/{id}")).await.0, 451);
    let (status, _) = call(&app, "POST", "/v1/resolve", Some(json!({"uri": PAGE}))).await;
    assert_eq!(status, 451);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM resource").await,
        0,
        "nothing is stored for a resolve"
    );
    page(&pool, PAGE, "Zeppelin").await;
    assert_eq!(claimed().await, None);
    assert_eq!(
        read(&app, "/v1/search?q=zeppelin").await.1["items"],
        json!([])
    );
    assert_eq!(read(&app, &format!("/v1/resources/{id}")).await.0, 451);

    lift(&pool, PAGE).await;
    assert_eq!(read(&app, &format!("/v1/resources/{id}")).await.0, 200);
    exec(&pool, "UPDATE resource SET resolver='web'").await;
    assert_eq!(claimed().await, Some(id));
}

/// No other service is asked about a link that is down; it waits its turn until it is lifted.
#[sqlx::test(migrations = "../../migrations")]
async fn no_other_service_is_asked_about_it(pool: PgPool) {
    use pinakes_core::also_on;
    page(&pool, PAGE, "Zeppelin").await;
    exec(&pool, "INSERT INTO also_on_dirty(resource_id) SELECT id FROM resource ON CONFLICT DO NOTHING; UPDATE also_on_dirty SET next_attempt_at=now()-interval '1 minute'").await;
    let config = Config::default();
    let cx = also_on::Context {
        egress: common::offline_egress(config.egress.clone()),
        config: std::sync::Arc::new(config),
    };
    suppress(&pool, PAGE).await;
    assert_eq!(also_on::drain(&pool, &cx, &[], 100).await.unwrap(), 0);
    lift(&pool, PAGE).await;
    assert_eq!(also_on::drain(&pool, &cx, &[], 100).await.unwrap(), 1);
}

/// An alias and its root are one item, whichever is named; an address never seen can be taken down
/// before anyone shares it.
#[sqlx::test(migrations = "../../migrations")]
async fn every_spelling_is_the_item(pool: PgPool) {
    let app = app(&pool);
    let root = page(&pool, PAGE, "Zeppelin").await;
    let short = "https://sho.example.org/z";
    let alias = pinakes_core::store::ensure_resource(&pool, short)
        .await
        .unwrap();
    sqlx::query("INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,'canonical')")
        .bind(&alias)
        .bind(&root)
        .execute(&pool)
        .await
        .unwrap();
    let item = suppress(&pool, short).await;
    assert_eq!(item.id, root);
    assert_eq!(item.uris, [PAGE, short]);
    for id in [&root, &alias] {
        assert_eq!(read(&app, &format!("/v1/resources/{id}")).await.0, 451);
    }
    // One found later is down as it is read, and is listed with the item by the next pass.
    let later = "https://sho.example.org/later";
    let late = pinakes_core::store::ensure_resource(&pool, later)
        .await
        .unwrap();
    sqlx::query("INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,'canonical')")
        .bind(&late)
        .bind(&root)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(read(&app, &format!("/v1/resources/{late}")).await.0, 451);
    suppression::sweep(&pool).await.unwrap();
    let listed = suppression::list(&pool, None, 10).await.unwrap();
    assert_eq!(listed[0].uris, [PAGE, later, short]);
    let lifted = suppression::lift(&pool, &Named::Id(alias), Source::Operator)
        .await
        .unwrap();
    assert!(!lifted.unwrap().suppressed);
    assert_eq!(read(&app, &format!("/v1/resources/{root}")).await.0, 200);

    let unseen = "https://unseen.example.org/a?utm_source=x";
    suppress(&pool, unseen).await;
    for uri in [unseen, "https://unseen.example.org/a"] {
        let (status, _) = call(&app, "POST", "/v1/resolve", Some(json!({"uri": uri}))).await;
        assert_eq!(status, 451, "{uri}");
        let stored = "SELECT count(*) FROM resource WHERE uri LIKE 'https://unseen.example.org/%'";
        assert_eq!(count(&pool, stored).await, 0, "{uri} is not stored");
    }
}

/// Each source holds and lifts its own order; the item is back once none holds it. The same order
/// twice is one, and another reason is noted.
#[sqlx::test(migrations = "../../migrations")]
async fn each_source_holds_its_own_order(pool: PgPool) {
    let id = page(&pool, PAGE, "Zeppelin").await;
    let app = app(&pool);
    let path = format!("/v1/resources/{id}");
    let named = Named::Uri(PAGE.into());
    let order = |source, reason| {
        let (pool, named) = (pool.clone(), named.clone());
        async move {
            suppression::suppress(&pool, &named, source, reason, false)
                .await
                .unwrap()
                .remove(0)
        }
    };
    let first = order(Source::Operator, Reason::Spam).await;
    assert_eq!(order(Source::Operator, Reason::Spam).await, first);
    order(Source::Operator, Reason::Malware).await;
    let both = order(Source::Moderation, Reason::Abuse).await;
    assert_eq!(
        both.orders
            .iter()
            .map(|o| (o.source.as_str(), o.reason.as_str()))
            .collect::<Vec<_>>(),
        [("moderation", "abuse"), ("operator", "malware")]
    );
    assert!(suppression::lift(&pool, &named, Source::Nexus)
        .await
        .unwrap()
        .is_none());
    let left = lift(&pool, PAGE).await;
    assert!(left.suppressed);
    assert_eq!(left.orders.len(), 1);
    assert_eq!(read(&app, &path).await.0, 451);
    assert!(suppression::lift(&pool, &named, Source::Operator)
        .await
        .unwrap()
        .is_none());
    let left = suppression::lift(&pool, &named, Source::Moderation)
        .await
        .unwrap()
        .unwrap();
    assert!(!left.suppressed);
    assert_eq!(read(&app, &path).await.0, 200);
    let log = suppression::log_page(&pool, None, 100).await.unwrap();
    let lines: Vec<_> = log
        .iter()
        .rev()
        .map(|l| (l.action.as_str(), l.source.as_str(), l.reason.as_str()))
        .collect();
    assert_eq!(
        lines,
        [
            ("suppressed", "operator", "spam"),
            ("suppressed", "operator", "malware"),
            ("suppressed", "moderation", "abuse"),
            ("lifted", "operator", "malware"),
            ("lifted", "moderation", "abuse"),
        ]
    );
    assert!(log.iter().all(|l| l.item_id == id));
    // The schema takes exactly the code's words.
    for source in Source::ALL {
        for reason in Reason::ALL {
            order(source, reason).await;
        }
    }
}

/// The operator's routes: the admin listener's alone, behind its token, with a reason of the list.
#[sqlx::test(migrations = "../../migrations")]
async fn the_operator_takes_items_down_on_the_admin_listener(pool: PgPool) {
    let id = page(&pool, PAGE, "Zeppelin").await;
    let order = json!({"uri": PAGE, "reason": "copyright"});
    let public = app(&pool);
    assert_eq!(
        call(&public, "POST", "/v1/suppressions", Some(order.clone()))
            .await
            .0,
        404
    );
    assert_eq!(
        call(&public, "DELETE", &format!("/v1/suppressions/{id}"), None)
            .await
            .0,
        404
    );
    let guarded = api::admin_router(state(
        &pool,
        Config {
            admin_token: Some("operator-token".into()),
            ..Config::default()
        },
    ));
    assert_eq!(
        call(&guarded, "POST", "/v1/suppressions", Some(order.clone()))
            .await
            .0,
        401
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM suppression").await, 0);

    let admin = api::admin_router(state(&pool, Config::default()));
    for bad in [
        json!({"reason": "spam"}),
        json!({"uri": PAGE, "id": id, "reason": "spam"}),
        json!({"id": "x", "reason": "spam"}),
        json!({"uri": "", "reason": "spam"}),
    ] {
        assert_eq!(
            call(&admin, "POST", "/v1/suppressions", Some(bad.clone()))
                .await
                .0,
            400,
            "{bad}"
        );
    }
    let (status, body) = call(
        &admin,
        "POST",
        "/v1/suppressions",
        Some(json!({"uri": PAGE, "reason": "dislike"})),
    )
    .await;
    assert_eq!(status, 422);
    assert!(
        !body.to_string().contains("dislike") && body["error"].as_str().unwrap().contains("reason")
    );
    let unknown = json!({"id": "0".repeat(32), "reason": "spam"});
    assert_eq!(
        call(&admin, "POST", "/v1/suppressions", Some(unknown))
            .await
            .0,
        404
    );

    let (status, first) = call(&admin, "POST", "/v1/suppressions", Some(order.clone())).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["items"][0]["id"], id);
    assert_eq!(first["items"][0]["orders"][0]["reason"], "copyright");
    assert_eq!(
        call(&admin, "POST", "/v1/suppressions", Some(order)).await,
        (200, first)
    );
    let other = json!({"uri": OTHER, "reason": "spam"});
    call(&admin, "POST", "/v1/suppressions", Some(other)).await;
    let (_, one) = read(&admin, "/v1/suppressions?limit=1").await;
    let next = one["next"].as_str().unwrap();
    let (_, two) = read(&admin, &format!("/v1/suppressions?limit=1&after={next}")).await;
    assert_ne!(one["items"][0]["id"], two["items"][0]["id"]);
    assert_eq!(two["next"], Value::Null);
    let path = format!("/v1/suppressions/{id}");
    let (status, lifted) = call(&admin, "DELETE", &path, None).await;
    assert_eq!((status, &lifted["suppressed"]), (200, &json!(false)));
    assert_eq!(call(&admin, "DELETE", &path, None).await.0, 404);
    assert_eq!(
        call(&admin, "DELETE", "/v1/suppressions/x", None).await.0,
        400
    );
    let (_, log) = read(&admin, "/v1/suppressions/log?limit=2").await;
    assert_eq!(log["lines"][0]["action"], "lifted");
    assert_eq!(log["lines"][0]["item_id"], id);
    let cursor = log["cursor"].as_i64().unwrap();
    let (_, rest) = read(&admin, &format!("/v1/suppressions/log?cursor={cursor}")).await;
    assert_eq!(rest["lines"].as_array().unwrap().len(), 1);
}

/// The public log is off unless switched on, and then says what was done and why, never to what.
#[sqlx::test(migrations = "../../migrations")]
async fn the_public_log_never_says_what_the_item_was(pool: PgPool) {
    let id = page(&pool, PAGE, "Zeppelin").await;
    suppress(&pool, PAGE).await;
    lift(&pool, PAGE).await;
    assert!(!Config::default().api.suppression_log);
    assert_eq!(read(&app(&pool), "/v1/suppressions/log").await.0, 404);
    let mut config = Config::default();
    config.api.suppression_log = true;
    let app = api::router(state(&pool, config));
    let (status, log) = read(&app, "/v1/suppressions/log").await;
    assert_eq!(status, 200);
    common::check_response("GET", "/v1/suppressions/log", 200, &log);
    let lines = log["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    for line in lines {
        let fields: Vec<&String> = line.as_object().unwrap().keys().collect();
        assert_eq!(fields, ["action", "date", "entry", "reason", "source"]);
        assert_eq!(line["date"].as_str().unwrap().len(), 10);
    }
    assert_eq!(lines[0]["entry"], lines[1]["entry"]);
    let text = log.to_string().to_lowercase();
    for said in [id.as_str(), "zeppelin", "example.org"] {
        assert!(!text.contains(said), "{text}");
    }
}

/// The OpenStreetMap download leaves the place out, imported or cached, with what an update
/// recorded of it, and is written again when a place in it goes down.
#[sqlx::test(migrations = "../../migrations")]
async fn the_dump_leaves_it_out(pool: PgPool) {
    let place = |n: i64| Card {
        source_id: format!("node/{n}"),
        uri: format!("https://www.openstreetmap.org/node/{n}"),
        r#type: "Restaurant".into(),
        name: format!("Place {n}"),
        keys: vec![format!("osm:node/{n}")],
        point: Some(Point {
            lat: 47.14,
            lon: 9.52,
        }),
        ..Card::default()
    };
    store::upsert(&pool, Catalogue::Osm, 1, &[place(1), place(2)], None)
        .await
        .unwrap();
    exec(&pool, "INSERT INTO osm_place(osm_type,osm_id,type,type_path,name,doc,fetch_doc,fetched_at,refresh_at,status) SELECT 'node',n,'Place',ARRAY['Thing','Place'],'Place '||n,'{}','{}',now(),now(),'ok' FROM generate_series(1,2) n;
        INSERT INTO osm_rename(osm_type,osm_id,changed_at,old_name,old_category,new_name) VALUES('node',1,now(),'Place 1 before','amenity/restaurant','Place 1');
        INSERT INTO osm_successor(old_type,old_id,new_type,new_id,basis) VALUES('node',9,'node',1,'wikidata');
        INSERT INTO osm_removed(osm_type,osm_id,name,category,point) VALUES('node',1,'Place 1','amenity/restaurant',ST_SetSRID(ST_MakePoint(9.52,47.14),4326))").await;
    let dir = common::unique_dir("suppression-dump");
    let text = || {
        let (pool, dir) = (pool.clone(), dir.clone());
        async move {
            pinakes_core::osm_dump::write(&pool, &dir, true)
                .await
                .unwrap();
            let file = std::fs::read(pinakes_core::osm_dump::path(&dir)).unwrap();
            let mut text = String::new();
            std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&file[..]), &mut text)
                .unwrap();
            text
        }
    };
    let lines = |text: &str| {
        text.lines()
            .filter(|l| l.contains("Place 1") || l.contains("successor"))
            .count()
    };
    assert_eq!(lines(&text().await), 4);
    let written = chrono::Utc::now();
    assert!(!pinakes_core::osm_dump::holds_suppressed(&pool, written)
        .await
        .unwrap());
    suppress(&pool, "https://www.openstreetmap.org/node/1").await;
    assert!(pinakes_core::osm_dump::holds_suppressed(&pool, written)
        .await
        .unwrap());
    let down = text().await;
    assert_eq!(lines(&down), 0, "{down}");
    assert!(down.contains("Place 2"));
    lift(&pool, "https://www.openstreetmap.org/node/1").await;
    assert_eq!(lines(&text().await), 4);
    std::fs::remove_dir_all(dir).unwrap();
}

/// What was written at the same moment as an order or a lift is put right by the next pass.
#[sqlx::test(migrations = "../../migrations")]
async fn the_pass_catches_what_an_order_missed(pool: PgPool) {
    let app = app(&pool);
    let item = "https://en.wikipedia.org/wiki/Item_1";
    suppress(&pool, item).await;
    suppress(&pool, PAGE).await;
    assert_eq!(suppression::sweep(&pool).await.unwrap(), 0);
    // Writers whose snapshot was older than the order.
    exec(&pool, "ALTER TABLE catalogue_card DISABLE TRIGGER divert_suppressed_card_insert; ALTER TABLE resource DISABLE TRIGGER park_suppressed_insert").await;
    import(&pool, 1, &[card(1, "Zeppelin")]).await;
    page(&pool, PAGE, "Zeppelin").await;
    exec(&pool, "ALTER TABLE catalogue_card ENABLE TRIGGER divert_suppressed_card_insert; ALTER TABLE resource ENABLE TRIGGER park_suppressed_insert").await;
    let revision = "SELECT sum(writes)::bigint FROM search_write";
    let before = count(&pool, revision).await;
    assert_eq!(suppression::sweep(&pool).await.unwrap(), 2);
    assert!(
        count(&pool, revision).await > before,
        "a kept page is read again"
    );
    assert_eq!(suppression::sweep(&pool).await.unwrap(), 0);
    assert_eq!(
        read(&app, "/v1/search?q=zeppelin").await.1["items"],
        json!([])
    );
    // Writers that still saw an order that was being lifted.
    exec(
        &pool,
        "DELETE FROM suppression; DELETE FROM suppression_address; DELETE FROM suppression_card",
    )
    .await;
    assert_eq!(suppression::sweep(&pool).await.unwrap(), 2);
    assert_eq!(suppression::sweep(&pool).await.unwrap(), 0);
    let (_, page) = read(&app, "/v1/search?q=zeppelin").await;
    assert_eq!(page["items"].as_array().unwrap().len(), 2, "{page}");
}

/// An episode that is down leaves its show's list and card, and a show that is down lends its list
/// to no other card of its group. An entry of a calendar feed goes with the feed.
#[sqlx::test(migrations = "../../migrations")]
async fn lists_that_name_it_leave_it_out(pool: PgPool) {
    let app = app(&pool);
    let episode = |n: u32| Episode {
        id: None,
        uri: format!("https://show.example.org/episode/{n}"),
        aliases: vec![],
        name: Some(format!("Episode {n}")),
        image: None,
        published: chrono::DateTime::from_timestamp(1_760_000_000 + i64::from(n) * 86_400, 0),
        guid: format!("ep-{n}"),
        stream: Some(Stream {
            url: format!("https://cdn.example.org/{n}.mp3"),
            media_type: "audio/mpeg".into(),
            duration_s: None,
            preview: false,
        }),
    };
    let show = |uri: &'static str, episodes| {
        let pool = pool.clone();
        async move {
            let id = pinakes_core::store::ensure_resource(&pool, uri)
                .await
                .unwrap();
            let mut doc = ResourceMeta::new(uri, "web", 86_400);
            doc.set_type("PodcastSeries");
            doc.name = Some("Show".into());
            doc.episodes = episodes;
            pinakes_core::store::save_document(&pool, &id, 0, &doc)
                .await
                .unwrap();
            tag(&pool, &id).await;
            groups::reconcile(&pool, &id, &Default::default()).await;
            id
        }
    };
    let feed_uri = "https://feeds.example.org/show.xml";
    let feed = show(feed_uri, Some(vec![episode(2), episode(1)])).await;
    let other = show("https://podcasts.example.org/show", None).await;
    grouped(&pool, &[&feed, &other]).await;
    let names = |list: &Value| -> Vec<String> {
        list.as_array()
            .into_iter()
            .flatten()
            .map(|e| e["name"].as_str().unwrap().to_owned())
            .collect()
    };
    suppress(&pool, "https://show.example.org/episode/2").await;
    for id in [&feed, &other] {
        let (_, list) = read(&app, &format!("/v1/resources/{id}/episodes")).await;
        assert_eq!(names(&list["items"]), ["Episode 1"]);
        let (_, card) = read(&app, &format!("/v1/resources/{id}")).await;
        assert_eq!(names(&card["episodes"]), ["Episode 1"]);
    }
    suppress(&pool, feed_uri).await;
    let (_, list) = read(&app, &format!("/v1/resources/{other}/episodes")).await;
    assert_eq!(list["items"], json!([]));

    let calendar = page(&pool, PAGE, "Zeppelin").await;
    sqlx::query("INSERT INTO occurrence(resource_id,uid,start_at,status,name,doc) VALUES($1,'u',now()+interval '1 day','scheduled','Zeppelin day',jsonb_build_object('type','Event','type_path',jsonb_build_array('Thing','Event'),'name','Zeppelin day','url','https://pages.example.org/zeppelin','site','pages.example.org','attributes','{}'::jsonb,'source','event','fetched_at',0,'ttl_secs',3600,'status','ok'))")
        .bind(&calendar)
        .execute(&pool)
        .await
        .unwrap();
    let body = json!({"uris": [PAGE]});
    let entries = || async {
        let (_, found) = call(&app, "POST", "/v1/occurrences/lookup", Some(body.clone())).await;
        let (_, page) = read(&app, "/v1/search?type=Event").await;
        assert!(
            found["items"].is_array() && page["items"].is_array(),
            "{found} {page}"
        );
        (
            found["items"].as_array().unwrap().len(),
            page["items"].as_array().unwrap().len(),
        )
    };
    assert_eq!(entries().await, (1, 1));
    suppress(&pool, PAGE).await;
    assert_eq!(entries().await, (0, 0));
    lift(&pool, PAGE).await;
    assert_eq!(entries().await, (1, 1));
}

/// A music card without an image borrows a group member's only while that member is up.
#[sqlx::test(migrations = "../../migrations")]
async fn it_lends_no_image_or_key(pool: PgPool) {
    let app = app(&pool);
    let song = |uri: &'static str, image: bool| {
        let pool = pool.clone();
        async move {
            let id = pinakes_core::store::ensure_resource(&pool, uri)
                .await
                .unwrap();
            let mut doc = ResourceMeta::new(uri, "web", 86_400);
            doc.set_type("MusicRecording");
            doc.name = Some("Zeppelin".into());
            if image {
                doc.image = Some("https://upload.wikimedia.org/z.jpg".into());
                doc.credits = serde_json::from_value(json!([{"field": "image", "provider": "wikimedia_commons", "source_url": "https://commons.wikimedia.org/wiki/File:Z.jpg", "author": null, "license": "CC0-1.0", "license_url": "https://creativecommons.org/publicdomain/zero/1.0/", "lang": null, "excerpted": false, "modified": false, "subject": null}])).unwrap();
            }
            pinakes_core::store::save_document(&pool, &id, 0, &doc)
                .await
                .unwrap();
            tag(&pool, &id).await;
            groups::reconcile(&pool, &id, &Default::default()).await;
            id
        }
    };
    let lender_uri = "https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC";
    let lender = song(lender_uri, true).await;
    let borrower = song("https://www.deezer.com/track/3135556", false).await;
    grouped(&pool, &[&lender, &borrower]).await;
    sqlx::query("INSERT INTO resource_key(resource_id,key,source,via,expires_at) VALUES($1,'isrc:GBAYE6800011','wikidata','wikidata',now()+interval '1 day')")
        .bind(&lender)
        .execute(&pool)
        .await
        .unwrap();
    let path = format!("/v1/resources/{borrower}");
    let seen = |card: &Value| {
        (
            card["image"].is_string(),
            card["keys"].to_string().contains("GBAYE6800011"),
        )
    };
    assert_eq!(seen(&read(&app, &path).await.1), (true, true));
    suppress(&pool, lender_uri).await;
    assert_eq!(seen(&read(&app, &path).await.1), (false, false));
    lift(&pool, lender_uri).await;
    assert_eq!(seen(&read(&app, &path).await.1), (true, true));
}

/// Two orders on two links built from one catalogue card: the card, and what else shows it, is back
/// only when neither holds it, whatever was imported between them.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_two_orders_hold_waits_for_both(pool: PgPool) {
    let mut one = card(1, "Zeppelin");
    let links = [PAGE, OTHER];
    for link in links {
        one.keys
            .push(pinakes_core::catalogue::link_key(link).unwrap());
    }
    import(&pool, 1, std::slice::from_ref(&one)).await;
    let cfg = QueueConfig {
        catalogues: join::joinable(&Default::default()),
        ..Default::default()
    };
    let mut ids = vec![];
    for link in links {
        let id = pinakes_core::store::ensure_resource(&pool, link)
            .await
            .unwrap();
        tag(&pool, &id).await;
        ids.push(id);
    }
    assert_eq!(join::referenced(&pool, &cfg, &ids).await, 2);
    let app = app(&pool);
    let of_card = format!("/v1/resources/by-uri?uri={}", one.uri);
    suppress(&pool, PAGE).await;
    // The rows forget their card, and an import writes it again.
    while join::drain(&pool, &cfg, 100).await.unwrap() > 0 {}
    import(&pool, 2, std::slice::from_ref(&one)).await;
    let second = suppression::suppress(
        &pool,
        &Named::Uri(OTHER.into()),
        Source::Moderation,
        Reason::Abuse,
        false,
    )
    .await
    .unwrap();
    assert_eq!(second[0].uris, [one.uri.as_str(), OTHER, PAGE]);

    let first = lift(&pool, PAGE).await;
    assert!(first.suppressed && first.orders.is_empty());
    assert_eq!(suppression::sweep(&pool).await.unwrap(), 0);
    assert_eq!(read(&app, &of_card).await.0, 451);
    assert_eq!(
        read(&app, "/v1/search?q=zeppelin").await.1["items"],
        json!([])
    );
    suppression::lift(&pool, &Named::Uri(OTHER.into()), Source::Moderation)
        .await
        .unwrap();
    while join::drain(&pool, &cfg, 100).await.unwrap() > 0 {}
    assert_eq!(read(&app, &of_card).await.0, 200);
    for id in &ids {
        assert_eq!(read(&app, &format!("/v1/resources/{id}")).await.0, 200);
    }
    assert_eq!(
        count(&pool, "SELECT count(*) FROM suppressed_card").await,
        0
    );
}

/// A link another item has is not taken down when an import gives it to a card that is.
#[sqlx::test(migrations = "../../migrations")]
async fn an_import_takes_no_other_item_down(pool: PgPool) {
    page(&pool, PAGE, "Zeppelin").await;
    let mut one = card(1, "Zeppelin Hall");
    import(&pool, 1, std::slice::from_ref(&one)).await;
    suppress(&pool, &one.uri).await;
    one.uri = PAGE.into();
    import(&pool, 2, &[one]).await;
    suppression::sweep(&pool).await.unwrap();
    let app = app(&pool);
    let (status, card) = read(&app, &format!("/v1/resources/by-uri?uri={PAGE}")).await;
    assert_eq!((status, &card["name"]), (200, &json!("Zeppelin")));
    assert_eq!(
        count(&pool, "SELECT count(*) FROM suppressed_card").await,
        1
    );
}

/// An order waits for the import that is writing the card, and takes down what it wrote; one that
/// waits too long changes nothing and says so.
#[sqlx::test(migrations = "../../migrations")]
async fn an_order_waits_for_an_import(pool: PgPool) {
    let one = card(1, "Zeppelin");
    import(&pool, 1, std::slice::from_ref(&one)).await;
    let rename = "UPDATE catalogue_card SET name='Zeppelin Hall',content_hash=sha256('x')";
    let mut writing = pool.begin().await.unwrap();
    sqlx::query(rename).execute(&mut *writing).await.unwrap();
    let named = Named::Uri(one.uri.clone());
    let error = suppression::suppress(&pool, &named, Source::Operator, Reason::Spam, false)
        .await
        .unwrap_err();
    assert!(error.is::<suppression::Busy>(), "{error}");
    assert_eq!(count(&pool, "SELECT count(*) FROM suppression").await, 0);
    let order = tokio::spawn({
        let pool = pool.clone();
        async move { suppression::suppress(&pool, &named, Source::Operator, Reason::Spam, false).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    writing.commit().await.unwrap();
    order.await.unwrap().unwrap();
    assert_eq!(count(&pool, "SELECT count(*) FROM catalogue_card").await, 0);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM suppressed_card WHERE name='Zeppelin Hall'"
        )
        .await,
        1
    );
    // And an import waits for a lift.
    let mut lifting = pool.begin().await.unwrap();
    sqlx::raw_sql("LOCK TABLE catalogue_card IN SHARE ROW EXCLUSIVE MODE; DELETE FROM suppression; DELETE FROM suppression_address; DELETE FROM suppression_card; SELECT release_suppressed_cards()")
        .execute(&mut *lifting)
        .await
        .unwrap();
    let imported = tokio::spawn({
        let (pool, one) = (pool.clone(), one.clone());
        async move { import(&pool, 2, &[one]).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    lifting.commit().await.unwrap();
    imported.await.unwrap();
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM catalogue_card WHERE name='Zeppelin'"
        )
        .await,
        1
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM suppressed_card").await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT cards FROM catalogue_state WHERE catalogue='wikidata'"
        )
        .await,
        1
    );
}

/// A site of the Tranco list that is down is not read, and is due again once it is lifted.
#[sqlx::test(migrations = "../../migrations")]
async fn a_listed_site_that_is_down_is_not_read(pool: PgPool) {
    use pinakes_core::catalogue::tranco::{claim_due, next_due};
    exec(&pool, "INSERT INTO catalogue_site(host,rank,listed_on,due_at) VALUES('down.example',1,current_date,now()-interval '1 day')").await;
    suppress(&pool, "https://down.example/").await;
    assert_eq!(claim_due(&pool, 10).await.unwrap(), []);
    assert_eq!(next_due(&pool).await.unwrap(), None);
    let metrics = pinakes_core::telemetry::Metrics::new().unwrap();
    metrics.refresh(&pool).await.unwrap();
    let waiting = metrics.catalogue_backlog.with_label_values(&["homepages"]);
    assert_eq!(waiting.get(), 0, "nor does it count as work");
    lift(&pool, "https://down.example/").await;
    assert!(next_due(&pool).await.unwrap().is_some());
    assert_eq!(
        claim_due(&pool, 10).await.unwrap(),
        [("down.example".into(), 1, true)]
    );
}

/// What is related to an item that is down is not said, nor through a member of its group.
#[sqlx::test(migrations = "../../migrations")]
async fn nothing_is_related_to_it(pool: PgPool) {
    let a = page(&pool, PAGE, "Zeppelin").await;
    let b = page(&pool, OTHER, "Zeppelin Bar").await;
    let app = app(&pool);
    let related = |id: String| {
        let app = app.clone();
        async move {
            let (status, page) = read(&app, &format!("/v1/search?related={id}")).await;
            (status, page["items"].as_array().map_or(0, Vec::len))
        }
    };
    // A row needs two shared taggers.
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) SELECT id,$1,'tag','airship','/pub/app/tags/2'||id,now() FROM resource")
        .bind(common::author(2))
        .execute(&pool)
        .await
        .unwrap();
    // A member of its group that nobody tagged is related through the item's taggers.
    let third = pinakes_core::store::ensure_resource(&pool, "https://third.example.org/z")
        .await
        .unwrap();
    let mut doc = ResourceMeta::new("https://third.example.org/z", "web", 86400);
    doc.name = Some("Zeppelin Inn".into());
    pinakes_core::store::save_document(&pool, &third, 0, &doc)
        .await
        .unwrap();
    groups::reconcile(&pool, &third, &Default::default()).await;
    grouped(&pool, &[&a, &third]).await;
    assert_eq!(related(a.clone()).await, (200, 1));
    assert_eq!(related(third.clone()).await, (200, 1));
    suppress(&pool, PAGE).await;
    assert_eq!(related(a.clone()).await.0, 451);
    assert_eq!(related(third.clone()).await, (200, 0));
    lift(&pool, PAGE).await;
    assert_eq!(related(third).await, (200, 1));
    assert_eq!(related(b).await.0, 200);
}

/// The agents' `social` tool answers for it as for a link nobody shared, and asks Nexus nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn agents_are_told_nothing_about_it(pool: PgPool) {
    page(&pool, PAGE, "Zeppelin").await;
    suppress(&pool, PAGE).await;
    let app = app(&pool);
    let tool = |name: &'static str, arguments: Value| {
        let app = app.clone();
        async move {
            let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}});
            let mut request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("host", "pinakes.example")
                .header("mcp-protocol-version", "2025-06-18")
                .body(Body::from(message.to_string()))
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "10.9.0.1:1".parse::<std::net::SocketAddr>().unwrap(),
            ));
            let response = app.oneshot(request).await.unwrap();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            String::from_utf8(bytes.to_vec()).unwrap()
        }
    };
    let answer = tool("social", json!({"uris": [PAGE]})).await;
    assert!(answer.contains("unknown_uris"), "{answer}");
    let answer = tool("card", json!({"uri": PAGE})).await;
    assert!(
        answer.contains("451") && answer.contains("asking again does not help"),
        "{answer}"
    );
}

/// The orders carry over to a new database as `pg_dump --data-only` writes them, which sets no
/// search path (docs/operations.md, Move to a new database).
#[sqlx::test(migrations = "../../migrations")]
async fn the_orders_can_be_copied_to_a_new_database(pool: PgPool) {
    exec(&pool, "BEGIN; SELECT set_config('search_path','',true);
        INSERT INTO public.suppression(item_id,source,reason) VALUES(repeat('a',32),'operator','spam');
        INSERT INTO public.suppression_address(address_id,item_id,uri) VALUES(repeat('a',32),repeat('a',32),'https://a.example/');
        INSERT INTO public.suppression_log(entry,action,item_id,source,reason) SELECT entry,'suppressed',item_id,source,reason FROM public.suppression;
        COMMIT;").await;
    assert_eq!(suppression::list(&pool, None, 10).await.unwrap().len(), 1);
}

/// A card is held by its place in its catalogue: two orders on it, a new link, the catalogue
/// dropped and imported anew, and it is back only when neither holds it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_that_moves_stays_down_for_every_order(pool: PgPool) {
    let mut one = card(1, "Zeppelin");
    one.keys
        .push(pinakes_core::catalogue::link_key(OTHER).unwrap());
    import(&pool, 1, std::slice::from_ref(&one)).await;
    let cfg = QueueConfig {
        catalogues: join::joinable(&Default::default()),
        ..Default::default()
    };
    let shared = pinakes_core::store::ensure_resource(&pool, OTHER)
        .await
        .unwrap();
    assert_eq!(join::referenced(&pool, &cfg, &[shared]).await, 1);
    suppress(&pool, &one.uri).await;
    let other = Named::Uri(OTHER.into());
    suppression::suppress(&pool, &other, Source::Moderation, Reason::Abuse, false)
        .await
        .unwrap();
    let app = app(&pool);
    let found = || async {
        let (_, page) = read(&app, "/v1/search?q=zeppelin").await;
        page["items"].as_array().unwrap().len()
    };
    let first = one.uri.clone();
    one.uri = "https://en.wikipedia.org/wiki/Item_1_moved".into();
    import(&pool, 2, std::slice::from_ref(&one)).await;
    lift(&pool, &first).await;
    assert_eq!(suppression::sweep(&pool).await.unwrap(), 0);
    assert_eq!(found().await, 0, "the other order holds it");
    store::drop_catalogue(&pool, Catalogue::Wikidata, |_| {})
        .await
        .unwrap();
    import(&pool, 1, std::slice::from_ref(&one)).await;
    assert_eq!(found().await, 0, "a new row of the same card");
    suppression::lift(&pool, &other, Source::Moderation)
        .await
        .unwrap();
    let moved = format!("/v1/resources/by-uri?uri={}", one.uri);
    assert_eq!(read(&app, &moved).await.0, 200);
    let left = "SELECT (SELECT count(*) FROM suppressed_card)+(SELECT count(*) FROM suppression_card)+(SELECT count(*) FROM suppression_address)";
    assert_eq!(count(&pool, left).await, 0);
}

/// A card that is down and moves onto the link of another item that is: lifting that one does not
/// bring it back.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_on_another_items_link_keeps_its_own_order(pool: PgPool) {
    let mut one = card(1, "Zeppelin");
    import(&pool, 1, std::slice::from_ref(&one)).await;
    suppress(&pool, &one.uri).await;
    suppress(&pool, PAGE).await;
    let first = std::mem::replace(&mut one.uri, PAGE.into());
    import(&pool, 2, &[one]).await;
    lift(&pool, PAGE).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM catalogue_card").await, 0);
    lift(&pool, &first).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM catalogue_card").await, 1);
}

/// What another card shows of an item goes with it: a post it quotes, a text or an image credited
/// to it.
#[sqlx::test(migrations = "../../migrations")]
async fn other_cards_show_nothing_taken_from_it(pool: PgPool) {
    let article = "https://en.wikipedia.org/wiki/Zeppelin";
    let quoted = "https://bsky.app/profile/a.example/post/1";
    let id = page(&pool, PAGE, "Zeppelin").await;
    let mut doc = ResourceMeta::new(PAGE, "web", 86400);
    doc.set_type("SocialMediaPosting");
    doc.name = Some("Zeppelin".into());
    doc.description = Some("A rigid airship.".into());
    doc.image = Some("https://upload.wikimedia.org/z.jpg".into());
    let credit = |field: &str, provider: &str, page: &str| json!({"field": field, "provider": provider, "source_url": page, "author": null, "license": "CC0-1.0", "license_url": null, "lang": null, "excerpted": false, "modified": false, "subject": null});
    let file = "https://commons.wikimedia.org/wiki/File:Z.jpg";
    doc.credits = serde_json::from_value(json!([
        credit("image", "wikimedia_commons", file),
        credit("description", "wikipedia", article),
    ]))
    .unwrap();
    let post = |url: &str, text: &str, quoted: Value| json!({"network": "bluesky", "url": url, "author": {"name": "A", "handle": "a.example", "avatar": null, "verified": null, "url": null}, "text": text, "published": null, "quoted": quoted});
    doc.post = serde_json::from_value(post(
        PAGE,
        "Look at this",
        post(quoted, "Quoted words", Value::Null),
    ))
    .unwrap();
    pinakes_core::store::save_document(&pool, &id, 0, &doc)
        .await
        .unwrap();
    let app = app(&pool);
    let path = format!("/v1/resources/{id}");
    let shows = || async {
        let read = read(&app, &path).await.1.to_string();
        let lookup = json!({"ids": [id]});
        let listed = call(&app, "POST", "/v1/resources/lookup", Some(lookup)).await;
        let listed = listed.1.to_string();
        ["Quoted words", "rigid airship", "z.jpg"].map(|what| {
            assert_eq!(read.contains(what), listed.contains(what), "{what}");
            read.contains(what)
        })
    };
    assert_eq!(shows().await, [true, true, true]);
    suppress(&pool, quoted).await;
    assert_eq!(shows().await, [false, true, true]);
    suppress(&pool, article).await;
    assert_eq!(shows().await, [false, false, true]);
    suppress(&pool, file).await;
    assert_eq!(shows().await, [false, false, false]);
    let (_, card) = read(&app, &path).await;
    assert_eq!(card["credits"], json!([]));
    assert_eq!(card["post"]["text"], "Look at this");
    for uri in [quoted, article, file] {
        lift(&pool, uri).await;
    }
    assert_eq!(shows().await, [true, true, true]);
}

/// Notes the candidates it is handed.
struct Candidates(std::sync::Mutex<Vec<String>>);
#[async_trait::async_trait]
impl pinakes_core::also_on::Source for Candidates {
    fn id(&self) -> &'static str {
        "wikidata"
    }
    fn applies(&self, _: &pinakes_core::also_on::Subject) -> bool {
        true
    }
    fn reads_candidates(&self) -> bool {
        true
    }
    async fn lookup(
        &self,
        _: &pinakes_core::also_on::Context,
        subject: &pinakes_core::also_on::Subject,
    ) -> anyhow::Result<pinakes_core::also_on::Found> {
        *self.0.lock().unwrap() = subject.candidates.clone();
        Ok(Default::default())
    }
}
/// A source that asks services about a group's links is handed none that is down, nor what was
/// derived from it.
#[sqlx::test(migrations = "../../migrations")]
async fn no_service_is_asked_about_it_for_another_card(pool: PgPool) {
    use pinakes_core::also_on;
    let a = page(&pool, PAGE, "Zeppelin").await;
    let b = page(&pool, OTHER, "Zeppelin Bar").await;
    grouped(&pool, &[&a, &b]).await;
    for (owner, link) in [
        (&a, "https://derived.example.org/of-a"),
        (&b, "https://derived.example.org/of-b"),
    ] {
        sqlx::query("INSERT INTO derived_link(resource_id,link_id,uri,site,source,via,expires_at) VALUES($1,$2,$3,'Pages','musicbrainz','musicbrainz',now()+interval '1 day')")
            .bind(owner)
            .bind(id_of(link))
            .bind(link)
            .execute(&pool)
            .await
            .unwrap();
    }
    let config = Config::default();
    let cx = also_on::Context {
        egress: common::offline_egress(config.egress.clone()),
        config: std::sync::Arc::new(config),
    };
    let source = std::sync::Arc::new(Candidates(Default::default()));
    let asked: [std::sync::Arc<dyn also_on::Source>; 1] = [source.clone()];
    let handed = || async {
        exec(&pool, "DELETE FROM also_on_dirty").await;
        sqlx::query("INSERT INTO also_on_dirty(resource_id,next_attempt_at) VALUES($1,now()-interval '1 minute')")
            .bind(&b)
            .execute(&pool)
            .await
            .unwrap();
        also_on::drain(&pool, &cx, &asked, 100).await.unwrap();
        let handed = source.0.lock().unwrap().join(" ");
        ["zeppelin", "of-a", "of-b"].map(|link| handed.contains(link))
    };
    assert_eq!(handed().await, [true, true, true]);
    suppress(&pool, PAGE).await;
    assert_eq!(handed().await, [false, false, true]);
    suppress(&pool, "https://derived.example.org/of-b").await;
    assert_eq!(handed().await, [false, false, false]);
}

/// A card that first comes to a link after it was taken down is the item too: it stays down when a
/// later import gives it another link.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_imported_after_the_order_stays_down(pool: PgPool) {
    let mut one = card(1, "Zeppelin");
    let first = one.uri.clone();
    suppress(&pool, &first).await;
    import(&pool, 1, std::slice::from_ref(&one)).await;
    one.uri = "https://en.wikipedia.org/wiki/Item_1_moved".into();
    import(&pool, 2, std::slice::from_ref(&one)).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM catalogue_card").await, 0);
    // Also one the pass took down.
    let other = card(2, "Zeppelin Bar");
    exec(
        &pool,
        "ALTER TABLE catalogue_card DISABLE TRIGGER divert_suppressed_card_insert",
    )
    .await;
    import(&pool, 2, std::slice::from_ref(&other)).await;
    exec(
        &pool,
        "ALTER TABLE catalogue_card ENABLE TRIGGER divert_suppressed_card_insert",
    )
    .await;
    exec(&pool, "INSERT INTO suppression_address(address_id,item_id,uri) SELECT repeat('b',32),item_id,'https://en.wikipedia.org/wiki/Item_2' FROM suppression").await;
    suppression::sweep(&pool).await.unwrap();
    let names = "SELECT count(*) FROM suppression_card WHERE card IN ('wikidata:Q1','wikidata:Q2')";
    assert_eq!(count(&pool, names).await, 2);
    lift(&pool, &first).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM catalogue_card").await, 2);
}

/// A link another card names in a spelling that no row holds is the item it is a spelling of.
#[sqlx::test(migrations = "../../migrations")]
async fn a_spelling_on_another_card_goes_with_its_root(pool: PgPool) {
    let spelling = "https://openlibrary.org/isbn/9780306406157";
    let root = pinakes_core::alias::root(spelling).expect("a root by the static rules");
    assert_ne!(root.root, spelling);
    let id = page(&pool, PAGE, "Zeppelin").await;
    sqlx::query("INSERT INTO derived_link(resource_id,link_id,uri,site,source,via,expires_at) VALUES($1,$2,$3,'Open Library','wikidata','wikidata',now()+interval '1 day')")
        .bind(&id)
        .bind(id_of(spelling))
        .bind(spelling)
        .execute(&pool)
        .await
        .unwrap();
    let app = app(&pool);
    let named = || async {
        let (_, card) = read(&app, &format!("/v1/resources/{id}")).await;
        card["also_on"].as_array().unwrap().len()
    };
    assert_eq!(named().await, 1);
    suppress(&pool, &root.root).await;
    assert_eq!(named().await, 0);
}
