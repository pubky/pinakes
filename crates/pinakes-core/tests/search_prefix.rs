//! A search page by activity or by newest reference, filtered or not, is read from its best ranked
//! resources first (`api::rank_prefix`), and is the page the whole read gives; the prefix is tried
//! once (a filtered page's, then a larger one), counted as held or missed; its reads stop with a
//! text turn's budget like the page's, and read only the prefix's rows.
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

/// An app on `pool` with these `limits` and the text index `index` (shared by apps compared).
fn app_on(
    pool: &PgPool,
    limits: Value,
    index: &std::sync::Arc<search_index::SearchIndex>,
) -> axum::Router {
    let config =
        Config::from_value(json!({"api": {"requests_per_minute": 10_000}, "limits": limits}))
            .unwrap();
    let mut state = AppState::new(pool.clone(), config).unwrap();
    state.search_index = index.clone();
    api::router(state)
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
/// every match once. In a catalogue this small a filtered page reads every match; from
/// `limits.search_prefix_filtered_from` scores on it reads a prefix too: the same rows page after
/// page. Here the first prefix is the 1,100 tied pages of another type, which hold none of the 11
/// recordings: no larger prefix could fill a page, so the page reads every match after one miss.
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
    // A catalogue this small (2,600 scores, under `limits.search_prefix_filtered_from`): a
    // filtered page reads every match.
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
    // From `limits.search_prefix_filtered_from` on it reads prefixes first: here 1,000, under the
    // 2,600 scores Postgres' row estimate holds (the seed analyzes the tables).
    let (app, _) = app_with(&pool, json!({"search_prefix_filtered_from": 1000}));
    let before = counters();
    let (read, _) = walk(&app, "/v1/search?limit=50&type=MusicRecording").await;
    assert_eq!(read.len(), 11);
    assert_eq!(
        counters(),
        (before.0, before.1 + 1),
        "past 1,000 scores by the row estimate: a prefix first"
    );
    // At 0 it always does, whatever the estimate.
    let (app, _) = app_with(&pool, json!({"search_prefix_filtered_from": 0}));
    let before = counters();
    let (read, pages) = walk(&app, "/v1/search?limit=50&type=MusicRecording").await;
    assert_eq!((pages, read.len()), (1, 11));
    assert_eq!(
        counters(),
        (before.0, before.1 + 1),
        "the first prefix held none of the matches: no larger one, the whole read"
    );
    let (whole, _) = walk(&app, "/v1/search?limit=50&type=MusicRecording&facet=type").await;
    same_rows("type=MusicRecording", &read, &whole);
    for path in [
        "/v1/search?limit=100&host=prefix.example",
        "/v1/search?limit=500&type=WebPage",
        "/v1/search?limit=200&tags=page",
        "/v1/search?limit=200&tags=page&match=all",
        "/v1/search?limit=300&sort=recent&host=prefix.example",
        "/v1/search?limit=500&author=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "/v1/search?limit=100&type=WebPage&exclude_type=MusicRecording&host=tie.example,prefix.example",
    ] {
        let before = counters();
        let (read, _) = walk(&app, path).await;
        assert!(!read.is_empty(), "{path}");
        assert!(counters().0 > before.0, "{path}: no page held");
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
    late_scores_walk(&pool, json!({})).await;
}
/// [`scores_written_after_the_first_page_are_in_the_prefix`], with the rows read by their IDs
/// (`limits.search_prefix_filtered_from` at 0): the late scores, also among the best ranked, are
/// read once each.
#[sqlx::test(migrations = "../../migrations")]
async fn scores_written_after_the_first_page_are_in_a_prefix_read_by_id(pool: PgPool) {
    late_scores_walk(&pool, json!({"search_prefix_filtered_from": 0})).await;
}
async fn late_scores_walk(pool: &PgPool, limits: Value) {
    let _counted = COUNTED.lock().await;
    seed(pool).await;
    let (app, _) = app_with(pool, limits);
    let path = "/v1/search?limit=500";
    let whole_path = format!("{path}&facet=type");
    let first = page(&app, path).await;
    let whole_first = page(&app, &whole_path).await;
    assert_eq!(ids(&first), ids(&whole_first));
    for statement in [
        "UPDATE resource_score SET score=600,updated_at=now()+interval '60 days' WHERE resource_id IN (SELECT md5('p'||i) FROM generate_series(1,1500,5) i)",
        "UPDATE resource_score SET score=2,updated_at=now()+interval '60 days' WHERE resource_id IN (SELECT md5('t'||i) FROM generate_series(1,1100) i ORDER BY 1 LIMIT 300)",
    ] {
        sqlx::query(statement).execute(pool).await.unwrap();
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
    // Same for `sort=recent`: prefix walk matches whole read across the referenced -> catalogue boundary.
    let recent_path = "/v1/search?sort=recent&limit=500";
    let before = counters();
    let (recent_read, _) = walk(&app, recent_path).await;
    assert!(counters().0 > before.0, "{recent_path}: no page held");
    let (recent_whole, _) = walk(&app, &format!("{recent_path}&facet=type")).await;
    same_rows(recent_path, &recent_read, &recent_whole);
    assert!(recent_read.len() > 2800, "no card listed");
    assert!(
        recent_read[..2800].iter().all(|id| referenced.contains(id)),
        "a card before a referenced unit in sort=recent"
    );
    assert!(recent_read[2800..]
        .iter()
        .all(|id| !referenced.contains(id)));
    // Filtered, with the cards listed (from `limits.search_prefix_filtered_from` on): the
    // referenced units' branch reads the prefixes, the cards their own branch; the same rows,
    // cards last.
    let (app, _) = app_with(&pool, json!({"search_prefix_filtered_from": 0}));
    for path in [
        "/v1/search?limit=500&host=prefix.example,en.wikipedia.org",
        "/v1/search?limit=500&type=WebPage,Mountain",
        "/v1/search?sort=recent&limit=500&host=prefix.example,en.wikipedia.org",
        "/v1/search?sort=recent&limit=500&type=WebPage,Mountain",
    ] {
        let before = counters();
        let (read, _) = walk(&app, path).await;
        assert!(counters().0 > before.0, "{path}: no page held");
        assert!(
            read.iter().any(|id| !referenced.contains(id)),
            "{path}: no card listed"
        );
        let (whole, _) = walk(&app, &format!("{path}&facet=type")).await;
        same_rows(path, &read, &whole);
    } // Cards alone match: the first prefix holds none of the referenced rows, so no larger prefix
      // is read (cards are in no prefix), only the whole read after one miss.
    let before = counters();
    let mountains = page(&app, "/v1/search?limit=50&type=Mountain").await;
    assert_eq!(ids(&mountains).len(), 50);
    assert_eq!(
        counters(),
        (before.0, before.1 + 1),
        "one prefix, then the whole read"
    );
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
    // The connection keeps prepared statements (a page read whole, here for its facets, is one).
    page(&app, "/v1/search?limit=50&type=WebPage&facet=type").await;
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

/// The rows of each table a plan reads (kept or filtered out, in every loop), and the tables it
/// scans whole.
fn reads(plan: &Value) -> (std::collections::HashMap<String, f64>, Vec<String>) {
    fn walk(
        node: &Value,
        read: &mut std::collections::HashMap<String, f64>,
        seq: &mut Vec<String>,
    ) {
        let n = |k: &str| node[k].as_f64().unwrap_or(0.0);
        if let Some(table) = node["Relation Name"].as_str() {
            *read.entry(table.to_owned()).or_default() +=
                (n("Actual Rows") + n("Rows Removed by Filter")) * n("Actual Loops");
            if node["Node Type"] == "Seq Scan" {
                seq.push(table.to_owned());
            }
        }
        for child in node["Plans"].as_array().into_iter().flatten() {
            walk(child, read, seq);
        }
    }
    let (mut read, mut seq) = (Default::default(), vec![]);
    walk(&plan[0]["Plan"], &mut read, &mut seq);
    (read, seq)
}

/// A filtered page read from a prefix reads that prefix's rows only: its references and its
/// occurrences each by resource, never a table whole. Beside the seed, 3,000 unscored pages of
/// the host hold 18,000 references and a feed of the host 5,000 occurrences (250 feeds of
/// another host 5,000 more), which the whole read (the same page with a facet) reads. A tag on
/// 11 of the tied pages and on 200 scored pages: the first prefix (the 1,100 tied pages) holds
/// 11, which as dense in ten times as many would fill a page of 100, so the larger one (2,600
/// scored resources) is read, and holds; each reads within its own rows.
#[sqlx::test(migrations = "../../migrations")]
async fn a_filtered_page_reads_only_its_prefixs_rows(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    for statement in [
        "INSERT INTO resource(id,uri,host,resolver,type,type_path,name,status,doc) SELECT md5('u'||i),'https://prefix.example/u/'||i,'prefix.example','web','WebPage',ARRAY['Thing','CreativeWork','WebPage'],'Unscored '||i,'ok',jsonb_build_object('type','WebPage','type_path',jsonb_build_array('Thing','CreativeWork','WebPage'),'name','Unscored '||i,'source','web','url','https://prefix.example/u/'||i,'status','ok','site','prefix.example','fetched_at',0,'ttl_secs',3600,'attributes','{}'::jsonb) FROM generate_series(1,3000) i",
        "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT md5('u'||i),repeat('a',52),'tag','/pub/test/unscored/'||i||'/'||k,'page',now()-k*interval '1 hour' FROM generate_series(1,3000) i,generate_series(1,6) k",
        "INSERT INTO resource(id,uri,host,resolver,type,type_path,name,status,doc) VALUES (md5('feed'),'https://prefix.example/feed.ics','prefix.example','event','DataFeed',ARRAY['Thing','CreativeWork','Dataset','DataFeed'],'Feed','ok',jsonb_build_object('type','DataFeed','type_path',jsonb_build_array('Thing','CreativeWork','Dataset','DataFeed'),'name','Feed','source','event','url','https://prefix.example/feed.ics','status','ok','site','prefix.example','fetched_at',0,'ttl_secs',3600,'attributes','{}'::jsonb))",
        "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES (md5('feed'),repeat('a',52),'tag','/pub/test/feed','page',now())",
        "INSERT INTO occurrence(resource_id,uid,recurrence_id,start_at,end_at,name,status,doc,content_hash) SELECT md5('feed'),'uid'||i,'',now()+i*interval '1 hour',now()+i*interval '1 hour'+interval '1 hour','Meetup '||i,'scheduled',jsonb_build_object('type','Event','type_path',jsonb_build_array('Thing','Event'),'name','Meetup '||i,'url','https://prefix.example/feed.ics','site','prefix.example','attributes','{}'::jsonb,'source','event','fetched_at',0,'ttl_secs',3600,'status','ok','start',to_char((now()+i*interval '1 hour') AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')),md5(i::text) FROM generate_series(1,5000) i",
        // 250 feeds of another host, 20 occurrences each: one feed is not every occurrence.
        "INSERT INTO resource(id,uri,host,resolver,type,type_path,name,status,doc) SELECT md5('sf'||f),'https://other.example/'||f||'.ics','other.example','event','DataFeed',ARRAY['Thing','CreativeWork','Dataset','DataFeed'],'Feed '||f,'ok',jsonb_build_object('type','DataFeed','type_path',jsonb_build_array('Thing','CreativeWork','Dataset','DataFeed'),'name','Feed '||f,'source','event','url','https://other.example/'||f||'.ics','status','ok','site','other.example','fetched_at',0,'ttl_secs',3600,'attributes','{}'::jsonb) FROM generate_series(1,250) f",
        "INSERT INTO occurrence(resource_id,uid,recurrence_id,start_at,end_at,name,status,doc,content_hash) SELECT md5('sf'||f),'uid'||i,'',now()+i*interval '1 hour',now()+i*interval '1 hour'+interval '1 hour','Talk '||i,'scheduled',jsonb_build_object('type','Event','type_path',jsonb_build_array('Thing','Event'),'name','Talk '||i),md5(f||'/'||i) FROM generate_series(1,250) f,generate_series(1,20) i",
        "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT md5('t'||i),repeat('a',52),'tag','/pub/test/mixed/t'||i,'mixed',now()-interval '1 day' FROM generate_series(1,11) i",
        "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT md5('p'||i),repeat('a',52),'tag','/pub/test/mixed/p'||i,'mixed',now()-interval '1 day' FROM generate_series(1,200) i",
        "ANALYZE",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    let (app, _) = app_with(&pool, json!({"search_prefix_filtered_from": 0}));
    let path = "/v1/search?limit=100&tags=mixed";
    page(&app, path).await;
    let before = counters();
    api::record_page_plans();
    let answer = page(&app, path).await;
    let plans = api::page_plans();
    assert_eq!(
        counters(),
        (before.0 + 1, before.1 + 1),
        "missed, then held"
    );
    assert_eq!(ids(&answer).len(), 100);
    assert_eq!(plans.len(), 2, "the two prefixes' pages");
    // The tied pages' references (1,111) and the scored pages' (2,811), each read by the
    // reference and the tag probes; never the 20,000 more.
    for (plan, most) in plans.iter().zip([3_000.0, 7_000.0]) {
        let (read, seq) = reads(plan);
        let rows = |table: &str| read.get(table).copied().unwrap_or(0.0);
        assert!(
            !seq.iter()
                .any(|t| ["reference", "occurrence", "resource"].contains(&t.as_str()))
                && rows("reference") <= most
                && rows("occurrence") <= 100.0,
            "scans {seq:?}, rows read {read:?}"
        );
    }
    // The whole read reads every occurrence of the host's feed (they rank last).
    api::record_page_plans();
    page(&app, "/v1/search?limit=100&host=prefix.example&facet=type").await;
    let (read, _) = reads(&api::page_plans()[0]);
    assert!(
        read.get("occurrence").copied().unwrap_or(0.0) >= 5_000.0,
        "the whole read: {read:?}"
    );
    let walk_path = "/v1/search?limit=500&host=prefix.example";
    let (walked, _) = walk(&app, walk_path).await;
    let (whole, _) = walk(&app, &format!("{walk_path}&facet=type")).await;
    assert_eq!(walked.len(), 1_500 + 200 + 3_000 + 1 + 5_000);
    same_rows(walk_path, &walked, &whole);
    let (walked, _) = walk(&app, path).await;
    let (whole, _) = walk(&app, &format!("{path}&facet=type")).await;
    assert_eq!(walked.len(), 211);
    same_rows(path, &walked, &whole);
}

/// A filtered page read from a prefix answers 304 to its own ETag, and once a write moves the
/// search revision, 200 with another ETag.
#[sqlx::test(migrations = "../../migrations")]
async fn a_filtered_prefix_page_keeps_its_etag_until_a_write(pool: PgPool) {
    use tower::ServiceExt;
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    let (app, _) = app_with(&pool, json!({"search_prefix_filtered_from": 0}));
    let path = "/v1/search?limit=100&type=WebPage";
    let get = |etag: Option<String>| {
        let app = app.clone();
        async move {
            let mut request = axum::http::Request::builder().uri(path);
            if let Some(etag) = etag {
                request = request.header("if-none-match", etag);
            }
            let mut request = request.body(axum::body::Body::empty()).unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.2:1234".parse::<std::net::SocketAddr>().unwrap(),
            ));
            let response = app.oneshot(request).await.unwrap();
            let etag = response
                .headers()
                .get("etag")
                .map(|e| e.to_str().unwrap().to_owned());
            (response.status().as_u16(), etag)
        }
    };
    let before = counters();
    let (status, etag) = get(None).await;
    assert_eq!(status, 200);
    assert!(counters().0 > before.0, "read from a prefix");
    let etag = etag.expect("an ETag");
    assert_eq!(get(Some(etag.clone())).await.0, 304);
    sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES (md5('p1'),repeat('b',52),'tag','/pub/test/new','page',now())")
        .execute(&pool)
        .await
        .unwrap();
    let (status, moved) = get(Some(etag.clone())).await;
    assert_eq!(status, 200);
    assert_ne!(moved.as_deref(), Some(etag.as_str()));
}

/// A text search the text index serves reads its candidates by ID from
/// `limits.search_prefix_filtered_from` on (here 0): the same rows, page after page, and the same
/// facets as below it (20,000, the default), on the same index and database; with a filter, tags,
/// trending, newest first, facets and catalogue cards.
#[sqlx::test(migrations = "../../migrations")]
async fn a_text_search_reads_its_candidates_by_id_with_the_same_answers(pool: PgPool) {
    let _counted = COUNTED.lock().await;
    seed(&pool).await;
    import_cards(&pool, 300).await;
    let index = search_index::SearchIndex::in_memory();
    index.set_catalogues(&Catalogue::ALL.map(|c| c.name()));
    index.sync(&pool).await.unwrap();
    let below = app_on(&pool, json!({}), &index);
    let above = app_on(&pool, json!({"search_prefix_filtered_from": 0}), &index);
    for path in [
        "/v1/search?q=page&limit=100",
        "/v1/search?q=page&type=WebPage&limit=100",
        "/v1/search?q=page&tags=page&limit=100",
        "/v1/search?q=tie&sort=trending&limit=100",
        "/v1/search?q=page&sort=recent&limit=100",
        "/v1/search?q=mountain&limit=100",
        "/v1/search?q=page&facet=type,tags,host&limit=100",
    ] {
        let (read, _) = walk(&above, path).await;
        let (whole, _) = walk(&below, path).await;
        assert!(!whole.is_empty(), "{path}");
        same_rows(path, &read, &whole);
        assert_eq!(
            page(&above, path).await["facets"],
            page(&below, path).await["facets"],
            "{path}"
        );
    }
}
