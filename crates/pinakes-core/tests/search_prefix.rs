//! A search page by activity or by newest reference with no filter is read from its best ranked
//! resources first (`api::rank_prefix`), and is the page the whole read gives; the prefix is tried
//! once, counted as held or missed; its reads stop with a text turn's budget like the page's.
use pinakes_core::{
    api::{self, AppState},
    catalogue::{store, Card, Catalogue},
    config::Config,
    search_index,
    telemetry::search_prefix_count,
};
use serde_json::{json, Value};
use sqlx::PgPool;
mod common;

/// The prefix counters are the process's: the tests that read them take turns.
static COUNTED: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 1,500 scored resources (more than a prefix of 1,000), 1,100 more tied at the top (more than a
/// prefix), 200 referenced without a score, a rare type and one host. Scores were updated under
/// 30 days apart: no two differ only by a whole halving, whose ranks would be equal but rounded
/// apart at each page's own instant.
async fn seed(pool: &PgPool) {
    for statement in [
        "INSERT INTO resource(id,uri,host,resolver,type,type_path,name,status,doc) SELECT md5('p'||i),'https://prefix.example/'||i,'prefix.example','web',t.type,t.path,'Page '||i,'ok',jsonb_build_object('type',t.type,'type_path',to_jsonb(t.path),'name','Page '||i,'source','web','url','https://prefix.example/'||i,'status','ok','site','prefix.example','fetched_at',0,'ttl_secs',3600,'attributes','{}'::jsonb) FROM generate_series(1,1700) i CROSS JOIN LATERAL (SELECT CASE WHEN i%150=0 THEN 'MusicRecording' ELSE 'WebPage' END AS type, CASE WHEN i%150=0 THEN ARRAY['Thing','CreativeWork','MusicRecording'] ELSE ARRAY['Thing','CreativeWork','WebPage'] END AS path) t",
        "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT md5('p'||i),repeat('a',52),'tag','/pub/test/tags/'||i,'page',now()-i*interval '1 minute' FROM generate_series(1,1700) i",
        // Scores of every kind of age; ties in rank broken by unit ID; 200 without a score. The
        // newest references fall on whole hours, as the ties' does: none is within a second of
        // another (the bound's margin), whatever the clock.
        "INSERT INTO resource_score(resource_id,score,updated_at,newest_at) SELECT md5('p'||i),1+(i*7)%97,now()-((i*13)%29)*interval '1 day',date_trunc('hour',now())-((i*11)%300)*interval '1 hour' FROM generate_series(1,1500) i",
        "INSERT INTO resource(id,uri,host,resolver,type,type_path,name,status,doc) SELECT md5('t'||i),'https://tie.example/'||i,'tie.example','web','WebPage',ARRAY['Thing','CreativeWork','WebPage'],'Tie '||i,'ok',jsonb_build_object('type','WebPage','type_path',jsonb_build_array('Thing','CreativeWork','WebPage'),'name','Tie '||i,'source','web','url','https://tie.example/'||i,'status','ok','site','tie.example','fetched_at',0,'ttl_secs',3600,'attributes','{}'::jsonb) FROM generate_series(1,1100) i",
        "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT md5('t'||i),repeat('a',52),'tag','/pub/test/ties/'||i,'tie',now()-interval '1 day' FROM generate_series(1,1100) i",
        "INSERT INTO resource_score(resource_id,score,updated_at,newest_at) SELECT md5('t'||i),1000,date_trunc('day',now())-interval '1 day',date_trunc('day',now())-interval '1 day' FROM generate_series(1,1100) i",
        "ANALYZE",
    ] {
        sqlx::query(statement).execute(pool).await.unwrap();
    }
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
            fame: n as f32 / (n as f32 + 100.0),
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
/// An app on `pool` with room for a walk's pages, the catalogues on (the default) and its own
/// text index (its bounds set by a test).
fn app(pool: &PgPool) -> (axum::Router, std::sync::Arc<search_index::SearchIndex>) {
    app_with(pool, json!({}))
}
/// [`app`] with these `limits`.
fn app_with(
    pool: &PgPool,
    limits: Value,
) -> (axum::Router, std::sync::Arc<search_index::SearchIndex>) {
    let config =
        Config::from_value(json!({"api": {"requests_per_minute": 10_000}, "limits": limits}))
            .unwrap();
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    let mut state = AppState::new(pool.clone(), config).unwrap();
    state.search_index = index.clone();
    (api::router(state), index)
}

/// The page at `path`, which must answer 200.
async fn page(app: &axum::Router, path: &str) -> Value {
    let (status, answer) = common::get_from(app, "127.0.0.2:1234", path).await;
    assert_eq!(status, 200, "{path}: {answer}");
    answer
}
/// The IDs of a page's rows.
fn ids(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect()
}
/// `path` with the cursor of `page`, if it has one.
fn next(path: &str, page: &Value) -> Option<String> {
    page["cursor"].as_str().map(|cursor| {
        format!(
            "{path}&cursor={}",
            url::form_urlencoded::byte_serialize(cursor.as_bytes()).collect::<String>()
        )
    })
}
/// Every row of the walk from `first` (a page of `path`) on, and the pages read.
async fn walk_on(app: &axum::Router, path: &str, first: Value) -> (Vec<String>, usize) {
    let mut rows = ids(&first);
    let mut pages = 1;
    let mut at = next(path, &first);
    while let Some(asked) = at {
        let answer = page(app, &asked).await;
        rows.extend(ids(&answer));
        pages += 1;
        at = next(path, &answer);
    }
    (rows, pages)
}
async fn walk(app: &axum::Router, path: &str) -> (Vec<String>, usize) {
    let first = page(app, path).await;
    walk_on(app, path, first).await
}
/// The prefix counters now: (held, missed).
fn counters() -> (u64, u64) {
    (search_prefix_count("held"), search_prefix_count("missed"))
}
/// Fails at the first row where `read` (the prefix's walk) differs from `whole`.
fn same_rows(path: &str, read: &[String], whole: &[String]) {
    if read != whole {
        let at = read
            .iter()
            .zip(whole)
            .position(|(a, b)| a != b)
            .unwrap_or(read.len().min(whole.len()));
        let near = |ids: &[String]| ids[at.saturating_sub(1)..(at + 2).min(ids.len())].to_vec();
        let missing = whole.iter().filter(|id| !read.contains(id)).count();
        panic!(
            "{path}: {} rows read, {} whole, first difference at {at}: {:?} / {:?}; {missing} of the whole missing",
            read.len(),
            whole.len(),
            near(read),
            near(whole)
        );
    }
}

/// Page after page, the prefix's walk is the whole read's (the same search with a facet, which
/// counts every match, so reads them all): the same rows in the same order. Of the six pages of
/// 500, four hold; the third misses (its prefix is the 1,100 tied rows again: those listed rank as
/// its cursor does) and the sixth (the last 100 scored and the unscored) too, each then reading
/// every match once; a filtered page never tries the prefix.
#[sqlx::test(migrations = "../../migrations")]
async fn a_page_from_the_best_ranked_resources_is_the_whole_reads_page(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    let (app, _) = app(&pool);
    for path in [
        "/v1/search?limit=500",
        "/v1/search?sort=recent&limit=500",
        "/v1/search?sort=activity&limit=500",
    ] {
        let before = counters();
        let (read, pages) = walk(&app, path).await;
        assert_eq!((pages, read.len()), (6, 2800), "{path}");
        assert_eq!(
            counters(),
            (before.0 + 4, before.1 + 2),
            "{path}: held, missed"
        );
        let (whole, _) = walk(&app, &format!("{path}&facet=type")).await;
        same_rows(path, &read, &whole);
    }
    for path in [
        "/v1/search?limit=50&type=MusicRecording",
        "/v1/search?limit=100&host=prefix.example",
    ] {
        let before = counters();
        let (read, _) = walk(&app, path).await;
        assert!(!read.is_empty(), "{path}");
        assert_eq!(
            counters(),
            before,
            "{path}: a filtered page reads every match"
        );
        let (whole, _) = walk(&app, &format!("{path}&facet=type")).await;
        same_rows(path, &read, &whole);
    }
    // One page that holds counts once.
    let before = counters();
    page(&app, "/v1/search?limit=50").await;
    assert_eq!(counters(), (before.0 + 1, before.1));
}

/// Scores written after a walk's first page are read as of their update, undecayed, so their
/// index key (their rank at their own update) overstates their rank at the page's instant: here
/// dated 60 days after it (a walk resumed after 60 days), 300 low scores rise to 600 (four times
/// that in the index, above the cursor's ~977) and 300 of the tied 1,000s fall to 2. The prefix
/// takes them in (`late`), and the rest of the walk is the whole read's.
#[sqlx::test(migrations = "../../migrations")]
async fn scores_written_after_the_first_page_are_in_the_prefix(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    let (app, _) = app(&pool);
    let path = "/v1/search?limit=500";
    let whole_path = format!("{path}&facet=type");
    let first = page(&app, path).await;
    let whole_first = page(&app, &whole_path).await;
    assert_eq!(ids(&first), ids(&whole_first));
    for statement in [
        "UPDATE resource_score SET score=600,updated_at=now()+interval '60 days' WHERE resource_id IN (SELECT md5('p'||i) FROM generate_series(1,1500,5) i)",
        "UPDATE resource_score SET score=2,updated_at=now()+interval '60 days' WHERE resource_id IN (SELECT md5('t'||i) FROM generate_series(1,1100) i ORDER BY 1 LIMIT 300)",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    let before = counters();
    let (read, pages) = walk_on(&app, path, first).await;
    let held = counters().0 - before.0;
    let (whole, _) = walk_on(&app, &whole_path, whole_first).await;
    same_rows(path, &read, &whole);
    assert!(held >= 3, "{held} of {pages} pages held");
}

/// With catalogue cards listed, the referenced units' branch reads the prefix too (a card nobody
/// referenced ranks below every referenced unit, `fame - 2`): page after page, the same rows as
/// the whole read, the cards after every referenced unit.
#[sqlx::test(migrations = "../../migrations")]
async fn a_page_with_catalogue_cards_reads_the_prefix_and_is_the_whole_reads_page(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    let referenced: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT id FROM resource")
            .fetch_all(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();
    import_cards(&pool, 300).await;
    let (app, _) = app(&pool);
    let path = "/v1/search?limit=500";
    let before = counters();
    let (read, _) = walk(&app, path).await;
    // As without cards (the third page's prefix is the ties again, the sixth ends in cards);
    // past the sixth the cursor ranks below every score and reads no prefix.
    assert_eq!(counters(), (before.0 + 4, before.1 + 2), "held, missed");
    let (whole, _) = walk(&app, &format!("{path}&facet=type")).await;
    same_rows(path, &read, &whole);
    assert!(read.len() > 2800, "no card listed");
    assert!(
        read[..2800].iter().all(|id| referenced.contains(id)),
        "a card before a referenced unit"
    );
    assert!(read[2800..].iter().all(|id| !referenced.contains(id)));
}

/// A page read from a prefix is planned for its own prefix every time, never kept as a prepared
/// statement whose generic plan would guess the prefix holds a row or two (and read every
/// resource's references again per row): after more pages than a statement takes to go generic,
/// the one connection holds no prepared page with a prefix.
#[sqlx::test(migrations = "../../migrations")]
async fn a_prefix_page_is_never_a_prepared_statement(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    let one = common::one_connection(&pool).await;
    let (app, _) = app(&one);
    let before = counters();
    for _ in 0..7 {
        page(&app, "/v1/search?limit=50").await;
    }
    assert_eq!(counters(), (before.0 + 7, before.1));
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_prepared_statements WHERE statement LIKE 'WITH %filtered AS%' AND statement LIKE '%r.id=ANY(%'",
    )
    .fetch_one(&one)
    .await
    .unwrap();
    let pages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_prepared_statements WHERE statement LIKE 'WITH %filtered AS%'",
    )
    .fetch_one(&one)
    .await
    .unwrap();
    assert_eq!(kept, 0, "a prefix page was kept as a prepared statement");
    // The connection keeps prepared statements (a filtered page's whole read is one).
    page(&app, "/v1/search?limit=50&type=WebPage").await;
    let after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_prepared_statements WHERE statement LIKE 'WITH %filtered AS%'",
    )
    .fetch_one(&one)
    .await
    .unwrap();
    assert_eq!(after, pages + 1);
}

/// Under a text turn (a search without text that may list catalogue cards holds one) the prefix
/// reads stop with its budget as the page does: held up past it (here by a lock on
/// `resource_score`), the search answers 503 with `Retry-After: 1`, counted once as `budget`, and
/// the statement no longer waits in Postgres.
#[sqlx::test(migrations = "../../migrations")]
async fn the_prefix_reads_stop_with_the_turns_budget(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    let (app, index) = app(&pool);
    page(&app, "/v1/search?limit=50").await;
    index.set_bounds(1, std::time::Duration::from_millis(500));
    let spent = pinakes_core::telemetry::search_index_busy_count("budget");
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE resource_score IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let (status, retry) = status_of(&app, "/v1/search?limit=50").await;
    let took = started.elapsed();
    let mut cancelled = false;
    for _ in 0..200 {
        if common::lock_waiters(&pool).await == 0 {
            cancelled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    lock.rollback().await.unwrap();
    assert_eq!((status, retry.as_deref()), (503, Some("1")));
    assert!(
        took < std::time::Duration::from_secs(4),
        "{took:?}: the budget, not the pool's 5 s"
    );
    assert!(cancelled, "a prefix read still waits for the lock");
    assert_eq!(
        pinakes_core::telemetry::search_index_busy_count("budget"),
        spent + 1
    );
}
/// A search's status and `Retry-After` header.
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

/// With catalogue cards listed, a page that holds reads about its prefix's scores (the prefix's
/// own reads and the page's rows), not every resource's (which the whole read, here the same page
/// with a facet, reads): 20,000 scored resources, a page of 50.
#[sqlx::test(migrations = "../../migrations")]
async fn a_page_with_catalogue_cards_reads_its_prefix_not_every_resource(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    for statement in [
        "INSERT INTO resource(id,uri,host,resolver,type,type_path,name,status,doc) SELECT md5('w'||i),'https://wide.example/'||i,'wide.example','web','WebPage',ARRAY['Thing','CreativeWork','WebPage'],'Wide '||i,'ok',jsonb_build_object('type','WebPage','type_path',jsonb_build_array('Thing','CreativeWork','WebPage'),'name','Wide '||i,'source','web','url','https://wide.example/'||i,'status','ok','site','wide.example','fetched_at',0,'ttl_secs',3600,'attributes','{}'::jsonb) FROM generate_series(1,20000) i",
        "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT md5('w'||i),repeat('a',52),'tag','/pub/test/wide/'||i,'wide',now()-i*interval '1 second' FROM generate_series(1,20000) i",
        "INSERT INTO resource_score(resource_id,score,updated_at,newest_at) SELECT md5('w'||i),1+i%997,now()-(i%29)*interval '1 day',now()-(i%300)*interval '1 hour' FROM generate_series(1,20000) i",
        "ANALYZE",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    import_cards(&pool, 50).await;
    // At this size a scan of every score costs the planner about what a thousand lookups do;
    // priced out, a read by IDs shows as one.
    sqlx::raw_sql("DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET enable_seqscan=off', current_database()); END $$")
        .execute(&pool)
        .await
        .unwrap();
    let one = common::one_connection(&pool).await;
    let (app, _) = app(&one);
    let read = "SELECT (coalesce(seq_tup_read,0)+coalesce(idx_tup_fetch,0))::int8 FROM pg_stat_user_tables WHERE relname='resource_score'";
    let reads = |path: &'static str| {
        let (app, one) = (app.clone(), one.clone());
        async move {
            let before = common::counted(&one, read).await;
            let answer = page(&app, path).await;
            assert_eq!(ids(&answer).len(), 50);
            common::counted(&one, read).await - before
        }
    };
    // Each once first: the plans and the caches are the same for both after.
    reads("/v1/search?limit=50").await;
    reads("/v1/search?limit=50&facet=type").await;
    let held = counters().0;
    let prefix = reads("/v1/search?limit=50").await;
    assert_eq!(counters().0, held + 1);
    let whole = reads("/v1/search?limit=50&facet=type").await;
    assert!(whole >= 20_000, "the whole read read {whole} scores");
    assert!(prefix < 5_000, "the page read {prefix} scores");
}

/// The prefix's bounds are its limits: with `limits.search_prefix_ties` at 501, a first page
/// whose best 501 resources are 1,100 tied ones reads every match (no prefix, nothing counted),
/// and with `limits.search_prefix_late` at 100, 600 scores written after a walk's first page make
/// each later page read every match; at the defaults both pages read their prefix.
#[sqlx::test(migrations = "../../migrations")]
async fn the_prefix_reads_within_its_limits(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    let path = "/v1/search?limit=500";
    let (ties, _) = app_with(
        &pool,
        json!({"search_prefix_rows": 501, "search_prefix_ties": 501}),
    );
    let (late, _) = app_with(&pool, json!({"search_prefix_late": 100}));
    let (wide, _) = app(&pool);
    let before = counters();
    let first = page(&ties, path).await;
    assert_eq!(counters(), before, "the ties are more than the limit");
    let wide_first = page(&wide, path).await;
    assert_eq!(counters(), (before.0 + 1, before.1));
    assert_eq!(ids(&first), ids(&wide_first));
    let late_first = page(&late, "/v1/search?limit=50").await;
    let wide_late_first = page(&wide, "/v1/search?limit=50").await;
    sqlx::query("UPDATE resource_score SET updated_at=now()+interval '1 day' WHERE resource_id IN (SELECT md5('p'||i) FROM generate_series(1,600) i)")
        .execute(&pool)
        .await
        .unwrap();
    let before = counters();
    page(&late, &next("/v1/search?limit=50", &late_first).unwrap()).await;
    assert_eq!(counters(), before, "more late scores than the limit");
    page(
        &wide,
        &next("/v1/search?limit=50", &wide_late_first).unwrap(),
    )
    .await;
    assert_eq!(counters().0 + counters().1, before.0 + before.1 + 1);
}
