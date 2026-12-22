//! A search whose page Postgres reads whole outside a text turn (a filtered page, a page whose
//! prefix missed, a heavy search) takes a turn of `limits.search_plain_reads` first, and a page
//! read that runs past the pool's statement timeout answers 503 with `Retry-After`, not 500.
use pinakes_core::{
    api::{self, AppState},
    catalogue::{store, Card, Catalogue},
    config::Config,
    telemetry::search_plain_busy_count,
};
use serde_json::json;
use sqlx::PgPool;
mod common;

/// The plain-read counters are the process's: the tests that read them take turns.
static COUNTED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

/// `n` Wikidata cards nobody referenced, from a full import that has finished.
async fn import_cards(pool: &PgPool, n: usize) {
    let cards: Vec<Card> = (1..=n)
        .map(|n| Card {
            source_id: format!("Q{n}"),
            uri: format!("https://en.wikipedia.org/wiki/Item_{n}"),
            r#type: "Mountain".into(),
            name: format!("Mountain {n}"),
            description: Some(format!("Mountain {n}, an item.")),
            keys: vec![format!("wikidata:Q{n}")],
            fame: 0.5,
            ..Card::default()
        })
        .collect();
    store::upsert(pool, Catalogue::Wikidata, 1, &cards, None)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET generation=1,last_import_at=now() WHERE catalogue=$1")
        .bind(Catalogue::Wikidata.name())
        .execute(pool)
        .await
        .unwrap();
}

/// A wide filtered page whose read runs past the pool's statement timeout (here 300 ms, held up
/// by a lock on `resource`; the daemon's pool cuts at 5 s) answers 503 with `Retry-After: 1`,
/// counted once as `timeout`, not 500; once the read is free again it answers.
#[sqlx::test(migrations = "../../migrations")]
async fn a_page_read_past_the_statement_timeout_answers_503(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    pinakes_core::store::ensure_resource(&pool, "https://shop.example/")
        .await
        .unwrap();
    let short = sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = '300ms'")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let app = api::router(AppState::new(short, Config::default()).unwrap());
    let path = "/v1/search?category=shop";
    assert_eq!(status_of(&app, path).await.0, 200);
    let timeouts = search_plain_busy_count("timeout");
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE resource IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let answer = status_of(&app, path).await;
    lock.rollback().await.unwrap();
    assert_eq!(answer, (503, Some("1".into())));
    assert_eq!(search_plain_busy_count("timeout"), timeouts + 1);
    assert_eq!(status_of(&app, path).await.0, 200);
}

/// A text search reads its cards after it gave its turn back, under the pool's statement timeout
/// alone: past it (here a lock on `catalogue_card`, or on `resource` where the text found only
/// links) it answers 503 with `Retry-After: 1` too, not 500.
#[sqlx::test(migrations = "../../migrations")]
async fn a_text_search_past_the_statement_timeout_answers_503(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    import_cards(&pool, 3).await;
    common::save_card(&pool, "https://shop.example/aurora", "WebPage").await;
    let config = Config::default();
    let mut state = AppState::new(short_pool(&pool).await, config.clone()).unwrap();
    let index = pinakes_core::search_index::SearchIndex::in_memory();
    index.set_catalogues(&config.catalogues.enabled_names());
    index.sync(&pool).await.unwrap();
    state.search_index = index;
    let app = api::router(state);
    for (path, table) in [
        ("/v1/search?q=mountain", "catalogue_card"),
        ("/v1/search?q=nothing-is-called-this", "resource"),
    ] {
        assert_eq!(status_of(&app, path).await.0, 200, "{path}");
        let mut lock = pool.begin().await.unwrap();
        sqlx::query(&format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"))
            .execute(&mut *lock)
            .await
            .unwrap();
        let answer = status_of(&app, path).await;
        lock.rollback().await.unwrap();
        assert_eq!(answer, (503, Some("1".into())), "{path}");
        assert_eq!(status_of(&app, path).await.0, 200, "{path}");
    }
}

/// With every plain-read turn taken, a burst of filtered searches that list no catalogue card
/// (a category, `referenced=true`, `sort=trending`) each waits
/// `limits.search_heavy_wait_ms` and answers 503 with `Retry-After: 1` (counted as `turn`), while
/// a page with catalogue cards (read under a text turn) still answers; a freed turn serves the
/// filtered searches again.
#[sqlx::test(migrations = "../../migrations")]
async fn a_burst_over_the_plain_reads_answers_503_while_card_reads_answer(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    for n in 0..20 {
        let id = pinakes_core::store::ensure_resource(&pool, &format!("https://plain.example/{n}"))
            .await
            .unwrap();
        sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES($1,repeat('a',52),'tag','/pub/test/plain/'||$2,'plain',now())")
            .bind(&id)
            .bind(n)
            .execute(&pool)
            .await
            .unwrap();
    }
    import_cards(&pool, 30).await;
    let config = Config::from_value(json!({"api": {"requests_per_minute": 10_000}, "limits": {
        "search_plain_reads": 2,
        "search_heavy_wait_ms": 200,
    }}))
    .unwrap();
    let state = AppState::new(pool.clone(), config).unwrap();
    let held = [
        state.hold_plain_read().unwrap(),
        state.hold_plain_read().unwrap(),
    ];
    let app = api::router(state);
    let busy = search_plain_busy_count("turn");
    // Filters only referenced links have, so no card is listed and no text turn is held.
    let filtered = [
        "/v1/search?category=shop",
        "/v1/search?category=food&tags=plain",
        "/v1/search?sort=recent&referenced=true&host=plain.example",
        "/v1/search?sort=trending&type=WebPage",
        "/v1/search?sort=recent&referenced=true&tags=plain",
    ];
    let burst =
        futures_util::future::join_all(filtered.iter().map(|path| status_of(&app, path))).await;
    for (path, answer) in filtered.iter().zip(&burst) {
        assert_eq!(answer, &(503, Some("1".into())), "{path}");
    }
    assert_eq!(
        search_plain_busy_count("turn"),
        busy + filtered.len() as u64
    );
    // A page with cards, read under a text turn, takes no plain read.
    let (status, page) = common::get_from(&app, "127.0.0.3:1", "/v1/search?limit=50").await;
    assert_eq!(status, 200, "{page}");
    assert!(page["items"].as_array().unwrap().len() > 20, "{page}");
    drop(held);
    for path in filtered {
        assert_eq!(status_of(&app, path).await.0, 200, "{path}");
    }
}

/// A pool whose statements stop at 300 ms (the daemon's at 5 s).
async fn short_pool(pool: &PgPool) -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = '300ms'")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap()
}

/// A heavy search read whole outside a text turn waits for its heavy turn and for a plain read
/// within one `limits.search_heavy_wait_ms`, so it answers 503 before the request's deadline:
/// here its heavy turn comes free 1.5 s into a 2 s wait and every plain read stays taken, so it
/// answers at about 2 s, never after a fresh 2 s wait for the plain read.
#[sqlx::test(migrations = "../../migrations")]
async fn a_heavy_search_waits_for_its_turns_within_one_wait(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    let config = Config::from_value(json!({"api": {"requests_per_minute": 10_000}, "limits": {
        "search_plain_reads": 1,
        "search_heavy_searches": 1,
        "search_heavy_wait_ms": 2000,
    }}))
    .unwrap();
    let state = AppState::new(pool.clone(), config).unwrap();
    let heavy = state.hold_heavy_search().unwrap();
    let _plain = state.hold_plain_read().unwrap();
    let app = api::router(state);
    let freed = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        drop(heavy);
    });
    let started = std::time::Instant::now();
    let answer = status_of(&app, "/v1/search?category=shop&facet=type").await;
    let waited = started.elapsed();
    freed.await.unwrap();
    assert_eq!(answer, (503, Some("1".into())));
    assert!(
        waited >= std::time::Duration::from_millis(1500)
            && waited < std::time::Duration::from_millis(3300),
        "{waited:?}"
    );
}

/// The reads of a page's best ranked resources first (its prefix: the late scores, then the
/// ranked rows) run past the pool's statement timeout as the page read does: 503 with
/// `Retry-After: 1` (counted as `timeout`), not 500. Here a lock on `resource_score` holds them
/// up, with the catalogues off (no text turn, so no turn's budget either).
#[sqlx::test(migrations = "../../migrations")]
async fn a_prefix_read_past_the_statement_timeout_answers_503(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    pinakes_core::store::ensure_resource(&pool, "https://shop.example/")
        .await
        .unwrap();
    let mut config = Config::default();
    config.catalogues.enabled = false;
    let app = api::router(AppState::new(short_pool(&pool).await, config).unwrap());
    assert_eq!(status_of(&app, "/v1/search").await.0, 200);
    let timeouts = search_plain_busy_count("timeout");
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE resource_score IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let answer = status_of(&app, "/v1/search").await;
    lock.rollback().await.unwrap();
    assert_eq!(answer, (503, Some("1".into())));
    assert_eq!(search_plain_busy_count("timeout"), timeouts + 1);
}

/// A heavy search that found no plain read read nothing: answered 503, it gets its facet units
/// back. One whose read ran past the statement timeout read for that long and costs in full. A
/// 12-unit search within a 14-unit budget: two busy answers in a row, or one and 429.
#[sqlx::test(migrations = "../../migrations")]
async fn only_a_search_that_found_no_plain_read_gets_its_units_back(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    pinakes_core::store::ensure_resource(&pool, "https://shop.example/")
        .await
        .unwrap();
    let config = || {
        Config::from_value(json!({"api": {"requests_per_minute": 14}, "limits": {
            "facet_cost": 3,
            "search_plain_reads": 1,
            "search_heavy_wait_ms": 200,
        }}))
        .unwrap()
    };
    let path = "/v1/search?category=shop&facet=type,tags,host,category";
    let state = AppState::new(pool.clone(), config()).unwrap();
    let plain = state.hold_plain_read().unwrap();
    let app = api::router(state);
    for _ in 0..2 {
        assert_eq!(status_of(&app, path).await.0, 503);
    }
    drop(plain);
    assert_eq!(status_of(&app, path).await.0, 200);
    // Past the statement timeout: charged in full.
    let app = api::router(AppState::new(short_pool(&pool).await, config()).unwrap());
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE resource IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let first = status_of(&app, path).await.0;
    let second = status_of(&app, path).await.0;
    lock.rollback().await.unwrap();
    assert_eq!((first, second), (503, 429));
}

/// A page whose best ranked resources first are read slowly and miss (here a score updated after
/// the page's instant with `limits.search_prefix_late` 0, read behind a 1.5 s lock on
/// `resource_score`) still gets its whole `limits.search_heavy_wait_ms` for a plain read: the
/// wait starts at its first wait, not before its reads. Every plain read is taken until 2.5 s;
/// with a 2 s wait from the miss it answers, with one from the search's start it could not.
#[sqlx::test(migrations = "../../migrations")]
async fn a_slow_prefix_miss_still_gets_its_whole_plain_wait(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    let id = pinakes_core::store::ensure_resource(&pool, "https://late.example/")
        .await
        .unwrap();
    sqlx::query("INSERT INTO resource_score(resource_id,score,updated_at,newest_at) VALUES($1,1,now()+interval '1 day',now())")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::from_value(json!({"api": {"requests_per_minute": 10_000}, "limits": {
        "search_plain_reads": 1,
        "search_heavy_wait_ms": 2000,
        "search_prefix_late": 0,
    }}))
    .unwrap();
    config.catalogues.enabled = false;
    let state = AppState::new(pool.clone(), config).unwrap();
    let plain = state.hold_plain_read().unwrap();
    let app = api::router(state);
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE resource_score IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let freed = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        lock.rollback().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        drop(plain);
    });
    let answer = status_of(&app, "/v1/search").await;
    freed.await.unwrap();
    assert_eq!(answer.0, 200, "{answer:?}");
}

/// From `limits.search_prefix_filtered_from` on (here 0), with the catalogues off and the only
/// plain-read turn held: a filtered page its first prefix holds answers, taking no turn; one whose
/// first prefix holds a few of its matches reads the larger prefix only after a plain-read turn,
/// so it waits and answers 503 with `Retry-After: 1`. 2,000 scored pages (the first prefix holds
/// the best 1,000) of `a.example`, every 30th of `b.example`: 33 in the first prefix, 66 in all.
#[sqlx::test(migrations = "../../migrations")]
async fn a_filtered_page_takes_a_plain_turn_only_past_its_first_prefix(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    for statement in [
        "INSERT INTO resource(id,uri,host,resolver,type,type_path,name,status,doc) SELECT md5('s'||i),'https://'||h.host||'/'||i,h.host,'web','WebPage',ARRAY['Thing','CreativeWork','WebPage'],'Page '||i,'ok',jsonb_build_object('type','WebPage','type_path',jsonb_build_array('Thing','CreativeWork','WebPage'),'name','Page '||i,'source','web','url','https://'||h.host||'/'||i,'status','ok','site',h.host,'fetched_at',0,'ttl_secs',3600,'attributes','{}'::jsonb) FROM generate_series(1,2000) i CROSS JOIN LATERAL (SELECT CASE WHEN i%30=0 THEN 'b.example' ELSE 'a.example' END AS host) h",
        "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT md5('s'||i),repeat('a',52),'tag','/pub/test/s/'||i,'page',now()-i*interval '1 minute' FROM generate_series(1,2000) i",
        "INSERT INTO resource_score(resource_id,score,updated_at,newest_at) SELECT md5('s'||i),3000-i,now()-interval '1 day',now()-i*interval '1 minute' FROM generate_series(1,2000) i",
        "ANALYZE",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    let mut config = Config::from_value(json!({"api": {"requests_per_minute": 10_000}, "limits": {
        "search_plain_reads": 1,
        "search_heavy_wait_ms": 300,
        "search_prefix_filtered_from": 0,
    }}))
    .unwrap();
    config.catalogues.enabled = false;
    let state = AppState::new(pool.clone(), config).unwrap();
    let app = api::router(state.clone());
    // Free, the narrow page reads its larger prefix, which holds.
    assert_eq!(
        status_of(&app, "/v1/search?host=b.example&limit=50")
            .await
            .0,
        200
    );
    let _held = state.hold_plain_read().unwrap();
    assert_eq!(
        status_of(&app, "/v1/search?host=a.example&limit=50")
            .await
            .0,
        200
    );
    let turns = search_plain_busy_count("turn");
    assert_eq!(
        status_of(&app, "/v1/search?host=b.example&limit=50").await,
        (503, Some("1".into()))
    );
    assert_eq!(search_plain_busy_count("turn"), turns + 1);
}
