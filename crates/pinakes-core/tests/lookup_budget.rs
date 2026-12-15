//! A batch lookup (`POST /v1/resources/lookup`, `/v1/changes/lookup`, `/v1/occurrences/lookup`)
//! costs one unit of the per-client budget for each started 50 entries, reads under a turn of
//! `limits.search_plain_reads` (none in time: 503 with `Retry-After: 1`, nothing read), and
//! moves only its first 50 entries' resources to the front of the refresh queue.
use axum::body::Body;
use axum::http::Request;
use pinakes_core::{
    api::{self, AppState},
    config::Config,
    telemetry::lookup_busy_count,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;

/// The three batch lookups.
const LOOKUPS: [&str; 3] = [
    "/v1/resources/lookup",
    "/v1/changes/lookup",
    "/v1/occurrences/lookup",
];

/// `n` links, none known.
fn uris(n: usize) -> Vec<String> {
    (0..n)
        .map(|n| format!("https://lookup.example/{n}"))
        .collect()
}

/// `method path` from `peer` (`address:port`) with `body`: the status and `Retry-After`.
async fn ask(
    app: &axum::Router,
    peer: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Option<String>) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        peer.parse::<std::net::SocketAddr>().unwrap(),
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    let retry = response
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_owned());
    (response.status().as_u16(), retry)
}

fn app(pool: &PgPool, config: Value) -> (axum::Router, AppState) {
    let state = AppState::new(pool.clone(), Config::from_value(config).unwrap()).unwrap();
    (api::router(state.clone()), state)
}

/// A 500-entry lookup costs 10 units on each route: at 12 a minute, a second one is refused
/// (its one unit at the budget layer stays spent) and one plain read is left. 100 entries cost
/// 2, 101 cost 3.
#[sqlx::test(migrations = "../../migrations")]
async fn a_lookup_costs_a_unit_for_each_started_50_entries(pool: PgPool) {
    let (app12, _) = app(&pool, json!({"api": {"requests_per_minute": 12}}));
    for (n, path) in LOOKUPS.iter().enumerate() {
        let peer = format!("127.0.0.{}:1", n + 2);
        let body = json!({"uris": uris(500)});
        assert_eq!(
            ask(&app12, &peer, "POST", path, Some(body.clone())).await.0,
            200,
            "{path}"
        );
        assert_eq!(
            ask(&app12, &peer, "POST", path, Some(body)).await.0,
            429,
            "{path}"
        );
        assert_eq!(
            ask(&app12, &peer, "GET", "/v1/info", None).await.0,
            200,
            "{path}"
        );
        assert_eq!(
            ask(&app12, &peer, "GET", "/v1/info", None).await.0,
            429,
            "{path}"
        );
    }
    let (app3, _) = app(&pool, json!({"api": {"requests_per_minute": 3}}));
    for (n, path) in LOOKUPS.iter().enumerate() {
        let (two, three) = (format!("127.0.1.{n}:1"), format!("127.0.2.{n}:1"));
        let body = |n| Some(json!({"uris": uris(n)}));
        assert_eq!(
            ask(&app3, &two, "POST", path, body(100)).await.0,
            200,
            "{path}"
        );
        assert_eq!(
            ask(&app3, &two, "GET", "/v1/info", None).await.0,
            200,
            "{path}"
        );
        assert_eq!(
            ask(&app3, &two, "GET", "/v1/info", None).await.0,
            429,
            "{path}"
        );
        assert_eq!(
            ask(&app3, &three, "POST", path, body(101)).await.0,
            200,
            "{path}"
        );
        assert_eq!(
            ask(&app3, &three, "GET", "/v1/info", None).await.0,
            429,
            "{path}"
        );
    }
}

/// With every plain-read turn taken, each lookup answers 503 with `Retry-After: 1` within
/// `limits.search_heavy_wait_ms` and moves nothing up the queue; a freed turn serves them again.
#[sqlx::test(migrations = "../../migrations")]
async fn a_lookup_with_no_turn_answers_503(pool: PgPool) {
    let id = pinakes_core::store::ensure_resource(&pool, "https://lookup.example/0")
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET priority_at=NULL,refresh_at=now()-interval '1 hour',lease_until=NULL WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let (app, state) = app(
        &pool,
        json!({"api": {"requests_per_minute": 10_000}, "limits": {
            "search_plain_reads": 2,
            "search_heavy_wait_ms": 200,
        }}),
    );
    let held = [
        state.hold_plain_read().unwrap(),
        state.hold_plain_read().unwrap(),
    ];
    let busy = lookup_busy_count("turn");
    for path in LOOKUPS {
        let body = json!({"uris": uris(3)});
        assert_eq!(
            ask(&app, "127.0.0.2:1", "POST", path, Some(body)).await,
            (503, Some("1".into())),
            "{path}"
        );
    }
    // The counter is the process's: no other test of this file finds no turn.
    assert_eq!(lookup_busy_count("turn"), busy + LOOKUPS.len() as u64);
    let moved: bool =
        sqlx::query_scalar("SELECT priority_at IS NOT NULL FROM resource WHERE id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!moved);
    drop(held);
    for path in LOOKUPS {
        let body = json!({"uris": uris(3)});
        assert_eq!(
            ask(&app, "127.0.0.2:1", "POST", path, Some(body)).await.0,
            200,
            "{path}"
        );
    }
}

/// A lookup of 60 overdue resources moves the first 50 to the front of the refresh queue; the
/// last 10 keep their place.
#[sqlx::test(migrations = "../../migrations")]
async fn a_lookup_moves_only_its_first_50_up_the_queue(pool: PgPool) {
    let links = uris(60);
    let mut ids = vec![];
    for link in &links {
        ids.push(
            pinakes_core::store::ensure_resource(&pool, link)
                .await
                .unwrap(),
        );
    }
    sqlx::query(
        "UPDATE resource SET priority_at=NULL,refresh_at=now()-interval '1 hour',lease_until=NULL",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (app, _) = app(&pool, json!({"api": {"requests_per_minute": 10_000}}));
    let body = json!({"uris": links});
    assert_eq!(
        ask(
            &app,
            "127.0.0.2:1",
            "POST",
            "/v1/resources/lookup",
            Some(body)
        )
        .await
        .0,
        200
    );
    let moved: Vec<String> =
        sqlx::query_scalar("SELECT id FROM resource WHERE priority_at IS NOT NULL ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let mut first: Vec<String> = ids[..50].to_vec();
    first.sort();
    assert_eq!(moved, first);
}
