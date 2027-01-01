//! The same-event hint: `maybe_same` on event cards names other events that are possibly the same
//! one, never merging anything.
use axum::{body::Body, extract::ConnectInfo, http::Request};
use chrono::{DateTime, Duration, DurationRound, Utc};
use http_body_util::BodyExt;
use pinakes_core::changes;
use pinakes_core::{
    api::{self, AppState},
    config::{Config, SameEventHint},
    event::{calendar, Organizer},
    model::{Point, ResourceMeta},
    same_event, store,
};
use serde_json::Value;
use sqlx::PgPool;
mod common;
use common::maybe_same_ids as named;
use tower::ServiceExt;

/// Wattwil, where the Ostschweiz meetup meets.
const WATTWIL: Point = Point {
    lat: 47.2991,
    lon: 9.0866,
};

/// A start in the window, on the minute.
fn soon() -> DateTime<Utc> {
    (Utc::now() + Duration::days(17))
        .duration_trunc(Duration::minutes(1))
        .unwrap()
}

/// `meters` north of `p`.
fn north(p: &Point, meters: f64) -> Point {
    Point {
        lat: p.lat + meters / 111_320.0,
        lon: p.lon,
    }
}

async fn event(
    pool: &PgPool,
    uri: &str,
    name: &str,
    start: DateTime<Utc>,
    at: Option<Point>,
) -> String {
    let mut doc = ResourceMeta::new(uri, "event_platform", 86400);
    doc.set_type("Event");
    doc.name = Some(name.into());
    doc.start = Some(start);
    doc.location = at;
    save(pool, &doc).await
}

/// Saved and tagged once, so search lists it.
async fn save(pool: &PgPool, doc: &ResourceMeta) -> String {
    let id = store::ensure_resource(pool, &doc.url).await.unwrap();
    store::save_document(pool, &id, 0, doc).await.unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag','meetup',$3,now()) ON CONFLICT DO NOTHING")
        .bind(&id)
        .bind("pubkyseedauthorpubkyseedauthorpubkyseedauthorpubkyse")
        .bind(format!("/pub/pubky.app/tags/{id}"))
        .execute(pool)
        .await
        .unwrap();
    id
}

/// The pass, until nothing is due. A unit that stays due fails the test instead of hanging it.
async fn pass(pool: &PgPool, config: &Config) {
    for _ in 0..10_000 {
        if same_event::drain(pool, config, 200).await.unwrap() == 0 {
            return;
        }
    }
    panic!("the same-event pass still has work after 10000 rounds");
}

/// How many of `ids` have a unit in a group, of how many units they have.
async fn grouped(pool: &PgPool, ids: &[String]) -> (i64, i64) {
    sqlx::query_as("SELECT count(group_id),count(*) FROM group_unit WHERE resource_id=ANY($1)")
        .bind(ids)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The keys stored for any resource.
async fn key_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM resource_key")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The ids on a page of search results.
fn listed(page: &Value) -> Vec<&str> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect()
}

async fn get(config: &Config, pool: &PgPool, path: &str) -> Value {
    let app = api::router(AppState::new(pool.clone(), config.clone()).unwrap());
    let mut request = Request::get(path).body(Body::empty()).unwrap();
    request.extensions_mut().insert(ConnectInfo(
        "127.0.0.1:4000".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200, "{path}");
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

async fn card(pool: &PgPool, id: &str) -> Value {
    get(&Config::default(), pool, &format!("/v1/resources/{id}")).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_meetup_on_three_sites_names_the_others(pool: PgPool) {
    let start = soon();
    let meetup = event(
        &pool,
        "https://www.meetup.com/einundzwanzig-bitcoin-meetup-schweiz/events/316480149/",
        "EINUNDZWANZIG Bitcoin Meetup Ostschweiz",
        start,
        Some(WATTWIL),
    )
    .await;
    let luma = event(
        &pool,
        "https://luma.com/einundzwanzig-ostschweiz",
        "Einundzwanzig Bitcoin Ostschweiz – November 🍕",
        start + Duration::minutes(2),
        Some(north(&WATTWIL, 150.0)),
    )
    .await;
    let site = event(
        &pool,
        "https://einundzwanzig-ostschweiz.ch/events/2026-11",
        "Einundzwanzig Ostschweiz Bitcoin Meetup (6.11.)",
        start - Duration::minutes(1),
        Some(north(&WATTWIL, 400.0)),
    )
    .await;
    let keys = key_count(&pool).await;
    pass(&pool, &Config::default()).await;
    let c = card(&pool, &meetup).await;
    let mut others = named(&c);
    others.sort();
    let mut want = vec![luma.as_str(), site.as_str()];
    want.sort();
    assert_eq!(others, want);
    for m in c["maybe_same"].as_array().unwrap() {
        let score = m["score"].as_f64().unwrap();
        assert!((0.5..=1.0).contains(&score), "{m}");
        assert!(m["uri"].as_str().unwrap().starts_with("https://"));
        assert!(m["site"].is_string() && m["start"].is_string(), "{m}");
    }
    let scores: Vec<f64> = c["maybe_same"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["score"].as_f64().unwrap())
        .collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "best first");
    // Symmetric: each names the meetup.
    for id in [&luma, &site] {
        assert!(named(&card(&pool, id).await).contains(&meetup.as_str()));
    }
    // A hint, never a group: with the pairs stored, every group is computed anew, and each
    // event still has its own card, no group and no key.
    common::regroup_all(&pool, &Config::default().groups).await;
    let hinted = [meetup.clone(), luma.clone(), site.clone()];
    assert_eq!(grouped(&pool, &hinted).await, (0, 3));
    assert_eq!(key_count(&pool).await, keys);
    for id in &hinted {
        let own = card(&pool, id).await;
        assert!(own["group"].is_null(), "{own}");
        assert!(!named(&own).is_empty(), "the hint stands: {own}");
    }
    // Nothing is collapsed: a search by group lists each of the three.
    let collapsed = get(
        &Config::default(),
        &pool,
        "/v1/search?type=Event&collapse=group",
    )
    .await;
    let mut rows = listed(&collapsed);
    rows.sort();
    let mut all: Vec<&str> = hinted.iter().map(String::as_str).collect();
    all.sort();
    assert_eq!(rows, all);
    // Search cards carry it too.
    let page = get(&Config::default(), &pool, "/v1/search?type=Event").await;
    let row = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == meetup.as_str())
        .unwrap();
    assert_eq!(row["maybe_same"].as_array().unwrap().len(), 2);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_card_shows_three_and_its_details_ten(pool: PgPool) {
    let start = soon();
    let first = event(
        &pool,
        "https://example.org/e0",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    for n in 1..=11 {
        event(
            &pool,
            &format!("https://example.org/e{n}"),
            "Bitcoin Meetup Wattwil",
            start,
            Some(WATTWIL),
        )
        .await;
    }
    pass(&pool, &Config::default()).await;
    // A resource read names up to ten; a search card up to three.
    let c = card(&pool, &first).await;
    assert_eq!(c["maybe_same"].as_array().unwrap().len(), 10);
    // Nothing is counted: with every group computed anew after the pass, no unit has a group,
    // and search lists every page, collapsed by group or not.
    common::regroup_all(&pool, &Config::default().groups).await;
    let (in_a_group, units): (i64, i64) =
        sqlx::query_as("SELECT count(group_id),count(*) FROM group_unit")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((in_a_group, units), (0, 12));
    assert!(card(&pool, &first).await["group"].is_null());
    let collapsed = get(
        &Config::default(),
        &pool,
        "/v1/search?type=Event&collapse=group",
    )
    .await;
    assert_eq!(listed(&collapsed).len(), 12);
    let page = get(&Config::default(), &pool, "/v1/search?type=Event").await;
    assert_eq!(page["items"].as_array().unwrap().len(), 12);
    let row = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == first.as_str())
        .unwrap();
    assert_eq!(row["maybe_same"].as_array().unwrap().len(), 3);
}

#[sqlx::test(migrations = "../../migrations")]
async fn other_times_places_names_and_one_feeds_occurrences_are_not_the_same(pool: PgPool) {
    let start = soon();
    let meetup = event(
        &pool,
        "https://www.meetup.com/zurich-bitcoin/events/1/",
        "Bitcoin Meetup Zürich",
        start,
        Some(Point {
            lat: 47.3769,
            lon: 8.5417,
        }),
    )
    .await;
    let zurich = Point {
        lat: 47.3769,
        lon: 8.5417,
    };
    // The same name two hours later; at the same time 30 km away; another name, same place
    // and time; and a place just over 500 m away.
    for (uri, name, at, place) in [
        (
            "https://luma.com/later",
            "Bitcoin Meetup Zürich",
            start + Duration::hours(2),
            zurich.clone(),
        ),
        (
            "https://luma.com/winterthur",
            "Bitcoin Meetup Zürich",
            start,
            Point {
                lat: 47.4988,
                lon: 8.7237,
            },
        ),
        (
            "https://luma.com/ethereum",
            "Ethereum Developers Zürich",
            start,
            zurich.clone(),
        ),
        (
            "https://luma.com/across-town",
            "Bitcoin Meetup Zürich",
            start,
            north(&zurich, 520.0),
        ),
    ] {
        event(&pool, uri, name, at, Some(place)).await;
    }
    // A weekly meetup's feed at the same place: only its occurrence that starts with the page
    // is possibly the same, and its occurrences never name each other.
    let feed = "https://example.org/zurich-bitcoin.ics";
    let ics = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:weekly\r\nDTSTART:{}\r\nRRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:Bitcoin Meetup Zürich\r\nGEO:47.3769;8.5417\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        start.format("%Y%m%dT%H%M%SZ")
    );
    let parsed = calendar::parse(feed, ics.as_bytes(), &Default::default(), Utc::now()).unwrap();
    let feed_id = save(&pool, &parsed).await;
    pass(&pool, &Config::default()).await;
    let c = card(&pool, &meetup).await;
    assert_eq!(named(&c), [feed_id.as_str()], "{c}");
    let first = &c["maybe_same"][0];
    assert_eq!(
        first["start"]
            .as_str()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap(),
        start
    );
    let occurrences = get(
        &Config::default(),
        &pool,
        &format!("/v1/resources/{feed_id}/occurrences?limit=10"),
    )
    .await;
    let items = occurrences["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    for o in items {
        let starts_together = o["start"]
            .as_str()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap()
            == start;
        let names: Vec<&str> = named(o);
        assert_eq!(
            names,
            if starts_together {
                vec![meetup.as_str()]
            } else {
                vec![]
            },
            "{o}"
        );
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_member_of_the_cards_own_group_is_never_listed(pool: PgPool) {
    let start = soon();
    let a = event(
        &pool,
        "https://example.org/a",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let b = event(
        &pool,
        "https://example.org/b",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
    // Once both are one group, the group says it; the hint does not repeat it.
    let group = "0123456789abcdef0123456789abcdef";
    sqlx::query("INSERT INTO \"group\"(id,curated) VALUES($1,true)")
        .bind(group)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE group_unit SET group_id=$1 WHERE unit_id=ANY($2)")
        .bind(group)
        .bind(vec![a.clone(), b.clone()])
        .execute(&pool)
        .await
        .unwrap();
    assert!(named(&card(&pool, &a).await).is_empty());
}

#[sqlx::test(migrations = "../../migrations")]
async fn all_day_events_match_on_their_local_date(pool: PgPool) {
    use chrono::TimeZone;
    let day = (Utc::now() + Duration::days(20)).date_naive();
    let zurich: chrono_tz::Tz = "Europe/Zurich".parse().unwrap();
    let midnight = zurich
        .from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap())
        .unwrap()
        .with_timezone(&Utc);
    let all_day = |uri: &str| {
        let mut doc = ResourceMeta::new(uri, "event_platform", 86400);
        doc.set_type("Event");
        doc.name = Some("Bitcoin Konferenz Wattwil".into());
        doc.start = Some(midnight);
        doc.event.all_day = Some(true);
        doc.event.tz = Some("Europe/Zurich".into());
        doc.location = Some(WATTWIL);
        doc
    };
    let a = save(&pool, &all_day("https://example.org/a")).await;
    let b = save(&pool, &all_day("https://example.org/b")).await;
    // A timed listing at 10:00 local that day is the same day; one the next day is not.
    let timed = event(
        &pool,
        "https://example.org/timed",
        "Bitcoin Konferenz Wattwil",
        midnight + Duration::hours(10),
        Some(WATTWIL),
    )
    .await;
    let next = event(
        &pool,
        "https://example.org/next",
        "Bitcoin Konferenz Wattwil",
        midnight + Duration::hours(34),
        Some(WATTWIL),
    )
    .await;
    pass(&pool, &Config::default()).await;
    let mut got = named(&card(&pool, &a).await)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    got.sort();
    let mut want = vec![b, timed];
    want.sort();
    assert_eq!(got, want);
    assert!(!named(&card(&pool, &a).await).contains(&next.as_str()));
}

/// An all-day listing in Auckland and a timed one at 21:00 in Los Angeles on one local date,
/// same name and organizer: their starts are 40 to 42 hours apart (UTC+12 or +13 against UTC-7
/// or -8). Whichever is read first, the one read later finds it.
#[sqlx::test(migrations = "../../migrations")]
async fn listings_on_one_local_date_in_far_zones_pair_whichever_is_read_first(pool: PgPool) {
    use chrono::TimeZone;
    let day = (Utc::now() + Duration::days(20)).date_naive();
    let listing = |uri: &str, name: &str, tz: &str, hour: u32, all_day: bool| {
        let zone: chrono_tz::Tz = tz.parse().unwrap();
        let mut doc = ResourceMeta::new(uri, "event_platform", 86400);
        doc.set_type("Event");
        doc.name = Some(name.into());
        doc.start = Some(
            zone.from_local_datetime(&day.and_hms_opt(hour, 0, 0).unwrap())
                .unwrap()
                .with_timezone(&Utc),
        );
        doc.event.all_day = all_day.then_some(true);
        doc.event.tz = Some(tz.into());
        doc.event.organizer = Some(Organizer {
            name: name.into(),
            url: Some(format!("https://example.org/{}", name.to_lowercase())),
        });
        doc
    };
    let pair = |name: &str| {
        let nz = listing(
            &format!("https://luma.com/{name}-nz"),
            name,
            "Pacific/Auckland",
            0,
            true,
        );
        let la = listing(
            &format!("https://meetup.com/{name}-la"),
            name,
            "America/Los_Angeles",
            21,
            false,
        );
        let apart = la.start.unwrap() - nz.start.unwrap();
        assert!(
            apart > Duration::hours(36) && apart < Duration::hours(50),
            "{apart}"
        );
        (nz, la)
    };
    // The later listing read first, then the earlier: its ring reaches forward to the later.
    let (nz, la) = pair("summit");
    let b = save(&pool, &la).await;
    pass(&pool, &Config::default()).await;
    let a = save(&pool, &nz).await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
    assert_eq!(named(&card(&pool, &b).await), [a.as_str()]);
    // The earlier read first, then the later: its ring reaches back to the earlier.
    let (nz, la) = pair("workshop");
    let a = save(&pool, &nz).await;
    pass(&pool, &Config::default()).await;
    let b = save(&pool, &la).await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
    assert_eq!(named(&card(&pool, &b).await), [a.as_str()]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_same_organizer_or_venue_counts_without_a_place(pool: PgPool) {
    let start = soon();
    let online = |uri: &str, name: &str| {
        let mut doc = ResourceMeta::new(uri, "event_platform", 86400);
        doc.set_type("Event");
        doc.name = Some(name.into());
        doc.start = Some(start);
        doc.event.organizer = Some(Organizer {
            name: "SatoShe".into(),
            url: Some("https://luma.com/SatoShe".into()),
        });
        doc
    };
    let a = save(
        &pool,
        &online("https://luma.com/satoshe-1", "SatoShe Bitcoin Basics"),
    )
    .await;
    let b = save(
        &pool,
        &online("https://satoshe.ch/basics", "SatoShe: Bitcoin Basics!"),
    )
    .await;
    // No place and another organizer: nothing to say where it is.
    let mut c = online("https://example.org/basics", "SatoShe Bitcoin Basics");
    c.event.organizer = None;
    save(&pool, &c).await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_change_or_the_window_moves_the_hint(pool: PgPool) {
    let start = soon();
    let a = event(
        &pool,
        "https://example.org/a",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let b_uri = "https://example.org/b";
    let b = event(&pool, b_uri, "Bitcoin Meetup Wattwil", start, Some(WATTWIL)).await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
    // The other page moves its start: the next pass drops the pair, from both sides.
    event(
        &pool,
        b_uri,
        "Bitcoin Meetup Wattwil",
        start + Duration::hours(3),
        Some(WATTWIL),
    )
    .await;
    pass(&pool, &Config::default()).await;
    assert!(named(&card(&pool, &a).await).is_empty());
    assert!(named(&card(&pool, &b).await).is_empty());
    // And back: the pair returns.
    event(&pool, b_uri, "Bitcoin Meetup Wattwil", start, Some(WATTWIL)).await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
    // Events that started more than a day ago, or start more than a year ahead, are never read.
    for (uri, at) in [
        ("https://example.org/past-a", Utc::now() - Duration::days(2)),
        ("https://example.org/past-b", Utc::now() - Duration::days(2)),
        (
            "https://example.org/far-a",
            Utc::now() + Duration::days(400),
        ),
        (
            "https://example.org/far-b",
            Utc::now() + Duration::days(400),
        ),
    ] {
        event(&pool, uri, "Bitcoin Meetup Wattwil", at, Some(WATTWIL)).await;
    }
    pass(&pool, &Config::default()).await;
    let read: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_unit")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(read, 2);
    // A unit that falls out of the window leaves with its pairs at the next sweep.
    sqlx::query("UPDATE same_event_unit SET start_at=now()-interval '2 days' WHERE unit_id=$1")
        .bind(&b)
        .execute(&pool)
        .await
        .unwrap();
    same_event::sweep(&pool, &Config::default()).await.unwrap();
    assert!(named(&card(&pool, &a).await).is_empty());
    // The sweep marks the event it no longer holds (b, still in the window), and the pass reads
    // it again.
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn off_removes_the_field_and_computes_nothing(pool: PgPool) {
    let mut off = Config::default();
    off.event.same_event_hint = SameEventHint::Off;
    let start = soon();
    let a = event(
        &pool,
        "https://example.org/a",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    event(
        &pool,
        "https://example.org/b",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    assert_eq!(same_event::drain(&pool, &off, 200).await.unwrap(), 0);
    let c = get(&off, &pool, &format!("/v1/resources/{a}")).await;
    assert!(c.get("maybe_same").is_none());
    let page = get(&off, &pool, "/v1/search?type=Event").await;
    assert!(page["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r.get("maybe_same").is_none()));
    // The event hint's examples go; the field stays while the recording hint is on, and goes
    // with both off.
    let doc = get(&off, &pool, "/v1/openapi.json").await;
    let text = doc.to_string();
    assert!(!text.contains("same-event-"));
    assert!(doc["components"]["schemas"]["Card"]["properties"]["maybe_same"].is_object());
    let mut both_off = off.clone();
    both_off.groups.same_recording_hint = SameEventHint::Off;
    let doc = get(&both_off, &pool, "/v1/openapi.json").await;
    assert!(!doc.to_string().contains("maybe_same"));
    let on = get(&Config::default(), &pool, "/v1/openapi.json").await;
    assert!(on["components"]["schemas"]["Card"]["properties"]["maybe_same"].is_object());
    // An event card with the hint on and nothing found says so with an empty list; a card that
    // is no event has no field.
    let c = card(&pool, &a).await;
    assert_eq!(c["maybe_same"], serde_json::json!([]));
    let mut page = ResourceMeta::new("https://example.org/page", "web", 86400);
    page.set_type("WebPage");
    page.name = Some("Bitcoin Meetup Wattwil".into());
    let page = save(&pool, &page).await;
    assert!(card(&pool, &page).await.get("maybe_same").is_none());
}

#[sqlx::test(migrations = "../../migrations")]
async fn names_are_compared_without_dates_filler_and_symbols(pool: PgPool) {
    for (name, want) in [
        (
            "EINUNDZWANZIG Bitcoin Meetup Ostschweiz",
            "einundzwanzig bitcoin ostschweiz",
        ),
        (
            "Bitcoin Meetup Zürich 🍻 #42 — 21.10.2026",
            "bitcoin zürich 42",
        ),
        ("Bitcoin-Stammtisch Zürich, Oktober", "bitcoin zürich"),
        ("Monthly Event: Nostr Night (Nov 6)", "nostr night"),
        ("Bitcoin Meetup Zürich (Oct 21), 19:00", "bitcoin zürich"),
        ("Meetup 2026-11-06 at 7pm", "at"),
        ("Bitcoin Weesen Nr. 30", "bitcoin weesen nr 30"),
        ("Meetup", ""),
    ] {
        let got: String = sqlx::query_scalar("SELECT same_event_name($1)")
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(got, want, "{name}");
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn names_that_keep_different_numbers_are_not_the_same(pool: PgPool) {
    let start = soon();
    let fifty = event(
        &pool,
        "https://example.org/50",
        "Bitcoin Meetup Wattwil #50",
        start,
        Some(WATTWIL),
    )
    .await;
    event(
        &pool,
        "https://example.org/51",
        "Bitcoin Meetup Wattwil #51",
        start,
        Some(WATTWIL),
    )
    .await;
    // A listing without the number may still be the same.
    let plain = event(
        &pool,
        "https://example.org/plain",
        "Bitcoin Meetup Wattwil (6.11.)",
        start,
        Some(WATTWIL),
    )
    .await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &fifty).await), [plain.as_str()]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_organizers_meetups_in_two_cities_are_not_the_same(pool: PgPool) {
    let start = soon();
    let city = |uri: &str, name: &str, at: Point| {
        let mut doc = ResourceMeta::new(uri, "event_platform", 86400);
        doc.set_type("Event");
        doc.name = Some(name.into());
        doc.start = Some(start);
        doc.location = Some(at);
        doc.event.organizer = Some(Organizer {
            name: "Einundzwanzig Schweiz".into(),
            url: Some("https://www.meetup.com/einundzwanzig-bitcoin-meetup-schweiz/".into()),
        });
        doc
    };
    let zurich = save(
        &pool,
        &city(
            "https://www.meetup.com/einundzwanzig-bitcoin-meetup-schweiz/events/1/",
            "EINUNDZWANZIG Bitcoin Meetup Zürich",
            Point {
                lat: 47.3769,
                lon: 8.5417,
            },
        ),
    )
    .await;
    let bern = save(
        &pool,
        &city(
            "https://www.meetup.com/einundzwanzig-bitcoin-meetup-schweiz/events/2/",
            "EINUNDZWANZIG Bitcoin Meetup Bern",
            Point {
                lat: 46.948,
                lon: 7.4474,
            },
        ),
    )
    .await;
    pass(&pool, &Config::default()).await;
    assert!(named(&card(&pool, &zurich).await).is_empty());
    assert!(named(&card(&pool, &bern).await).is_empty());
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_event_that_becomes_an_alias_leaves_the_hint(pool: PgPool) {
    let start = soon();
    let b = event(
        &pool,
        "https://example.org/b",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let c = event(
        &pool,
        "https://example.org/c",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &c).await), [b.as_str()]);
    // B turns out to be a spelling of A: C stops naming it at once, and the sweep drops its unit.
    let a = event(
        &pool,
        "https://example.org/a",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    sqlx::query("INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,'canonical')")
        .bind(&b)
        .bind(&a)
        .execute(&pool)
        .await
        .unwrap();
    assert!(!named(&card(&pool, &c).await).contains(&b.as_str()));
    same_event::sweep(&pool, &Config::default()).await.unwrap();
    pass(&pool, &Config::default()).await;
    let held: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_unit WHERE resource_id=$1")
        .bind(&b)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(held, 0);
    assert_eq!(named(&card(&pool, &c).await), [a.as_str()]);
}

#[test]
fn an_api_feed_is_named_by_a_page_a_person_can_open() {
    use pinakes_core::event::adapters::cursor::human_page;
    for (feed, page) in [
        (
            "https://portal.einundzwanzig.space/api/changes",
            Some("https://portal.einundzwanzig.space/"),
        ),
        (
            "https://api.btcmap.org/v4/events",
            Some("https://btcmap.org/"),
        ),
        ("https://example.org/meetups.ics", None),
    ] {
        assert_eq!(human_page(feed).as_deref(), page, "{feed}");
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn events_stored_before_the_hint_are_read_at_once(pool: PgPool) {
    let start = soon();
    let mut ids = vec![];
    for n in 0..3 {
        ids.push(
            event(
                &pool,
                &format!("https://example.org/{n}"),
                "Bitcoin Meetup Wattwil",
                start,
                Some(WATTWIL),
            )
            .await,
        );
    }
    // As if nothing had marked them: the sweep finds them.
    sqlx::query("DELETE FROM same_event_dirty")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        same_event::sweep(&pool, &Config::default()).await.unwrap(),
        3
    );
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &ids[0]).await).len(), 2);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_search_page_changes_its_etag_when_its_hint_does(pool: PgPool) {
    let start = soon();
    for n in 0..2 {
        event(
            &pool,
            &format!("https://example.org/{n}"),
            "Bitcoin Meetup Wattwil",
            start,
            Some(WATTWIL),
        )
        .await;
    }
    let etag = || async {
        let app = api::router(AppState::new(pool.clone(), Config::default()).unwrap());
        let mut request = Request::get("/v1/search?type=Event")
            .body(Body::empty())
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:4000".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let response = app.oneshot(request).await.unwrap();
        response.headers()["etag"].to_str().unwrap().to_owned()
    };
    let before = etag().await;
    pass(&pool, &Config::default()).await;
    assert_ne!(etag().await, before);
}

/// A pass stopped after claiming loses nothing, without waiting for the sweep: its claim runs
/// out and the next pass reads the event again, dropping the pair its old start made. A change
/// marked while a claim is held is read too.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stopped_pass_leaves_no_pair_stale(pool: PgPool) {
    let config = Config::default();
    let start = soon();
    let a = event(
        &pool,
        "https://example.org/a",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let b_uri = "https://example.org/b";
    let b = event(&pool, b_uri, "Bitcoin Meetup Wattwil", start, Some(WATTWIL)).await;
    pass(&pool, &config).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
    // The other page moves its start three hours; a pass claims it and stops before reading it.
    let moved = start + Duration::hours(3);
    event(&pool, b_uri, "Bitcoin Meetup Wattwil", moved, Some(WATTWIL)).await;
    let claimed = same_event::claim(&pool, 25, std::time::Duration::ZERO)
        .await
        .unwrap();
    assert!(claimed.iter().any(|(id, _)| id == &b), "{claimed:?}");
    // The claim has run out: the next pass (no sweep) reads it, and the pair goes.
    pass(&pool, &config).await;
    assert!(named(&card(&pool, &a).await).is_empty());
    assert!(named(&card(&pool, &b).await).is_empty());
    // A claim is held (another pass is reading the page) when it moves back: the change moves
    // the entry back to now, and the next pass pairs the two again.
    event(
        &pool,
        b_uri,
        "Bitcoin Meetup Wattwil",
        moved + Duration::minutes(1),
        Some(WATTWIL),
    )
    .await;
    let held = same_event::claim(&pool, 25, std::time::Duration::from_secs(300))
        .await
        .unwrap();
    assert!(held.iter().any(|(id, _)| id == &b), "{held:?}");
    event(&pool, b_uri, "Bitcoin Meetup Wattwil", start, Some(WATTWIL)).await;
    pass(&pool, &config).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
}

/// A claim that ran out never settles: a change saved after it ran out leaves the entry's time
/// as it was (the trigger only moves it earlier), so the old pass finishing late must not drop
/// the entry; the next pass reads the change.
#[sqlx::test(migrations = "../../migrations")]
async fn an_expired_claim_never_drops_a_later_change(pool: PgPool) {
    let config = Config::default();
    let start = soon();
    let a = event(
        &pool,
        "https://example.org/a",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let b_uri = "https://example.org/b";
    let b = event(&pool, b_uri, "Bitcoin Meetup Wattwil", start, Some(WATTWIL)).await;
    pass(&pool, &config).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
    // A pass claims b (the lease already over), then b moves three hours, then that pass finishes.
    event(
        &pool,
        b_uri,
        "Bitcoin Meetup Wattwil",
        start + Duration::minutes(1),
        Some(WATTWIL),
    )
    .await;
    let claimed = same_event::claim(&pool, 25, std::time::Duration::ZERO)
        .await
        .unwrap();
    let (_, claim) = claimed.iter().find(|(id, _)| id == &b).unwrap().clone();
    event(
        &pool,
        b_uri,
        "Bitcoin Meetup Wattwil",
        start + Duration::hours(3),
        Some(WATTWIL),
    )
    .await;
    same_event::settle(&pool, &b, &claim).await.unwrap();
    let due: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM same_event_dirty WHERE resource_id=$1 AND next_attempt_at<=now()",
    )
    .bind(&b)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(due, 1, "the expired claim left the entry due");
    pass(&pool, &config).await;
    assert!(named(&card(&pool, &a).await).is_empty());
}

/// Each read that changes pairs moves the revision search pages hash into their ETag, in its own
/// commit: a pass stopped after one resource leaves no cached page answering with old hints.
#[sqlx::test(migrations = "../../migrations")]
async fn each_read_that_changes_pairs_moves_the_revision(pool: PgPool) {
    let start = soon();
    let a = event(
        &pool,
        "https://example.org/a",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let b_uri = "https://example.org/b";
    let b = event(&pool, b_uri, "Bitcoin Meetup Wattwil", start, Some(WATTWIL)).await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &a).await), [b.as_str()]);
    let revision = || async {
        sqlx::query_scalar::<_, i64>("SELECT revision FROM search_revision")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = revision().await;
    event(
        &pool,
        b_uri,
        "Bitcoin Meetup Wattwil",
        start + Duration::hours(3),
        Some(WATTWIL),
    )
    .await;
    assert_eq!(same_event::read(&pool, &b).await.unwrap(), 1);
    assert!(revision().await > before);
    assert!(named(&card(&pool, &a).await).is_empty());
    // A read that changes nothing leaves it.
    let after = revision().await;
    assert_eq!(same_event::read(&pool, &b).await.unwrap(), 0);
    assert_eq!(revision().await, after);
}

/// How many pairs each unit names (`by` unit_id) or is named by (`by` other_id): the most.
async fn most(pool: &PgPool, by: &str) -> i64 {
    sqlx::query_scalar(&format!(
        "SELECT coalesce(max(n),0) FROM (SELECT count(*) AS n FROM same_event GROUP BY {by}) c"
    ))
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The units one unit's stored list names (a card shows three).
async fn stored(pool: &PgPool, id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT other_id FROM same_event WHERE unit_id=$1")
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// A unit that changes takes its pairs from the units that named it, and those are read again, so
/// none is left without the hint. A crowd's pairs spread over it, and no unit is named by more
/// than forty, which bounds the units one change marks.
#[sqlx::test(migrations = "../../migrations")]
async fn a_changed_event_leaves_no_neighbour_without_a_hint(pool: PgPool) {
    let start = soon();
    let mut crowd = vec![];
    for n in 0..101 {
        crowd.push(
            event(
                &pool,
                &format!("https://example.org/crowd/{n}"),
                "Bitcoin Meetup Wattwil",
                start,
                Some(WATTWIL),
            )
            .await,
        );
    }
    pass(&pool, &Config::default()).await;
    assert_eq!(most(&pool, "unit_id").await, 20);
    assert!(most(&pool, "other_id").await <= 40);
    // The twenty the first one names move three hours later.
    let picked = stored(&pool, &crowd[0]).await;
    assert_eq!(picked.len(), 20);
    for id in &picked {
        let n = crowd.iter().position(|c| c == id).unwrap();
        event(
            &pool,
            &format!("https://example.org/crowd/{n}"),
            "Bitcoin Meetup Wattwil",
            start + Duration::hours(3),
            Some(WATTWIL),
        )
        .await;
    }
    pass(&pool, &Config::default()).await;
    for id in crowd.iter().filter(|id| !picked.contains(id)) {
        assert!(!stored(&pool, id).await.is_empty(), "{id} lost its hint");
    }
    for id in &picked {
        let names = stored(&pool, id).await;
        assert_eq!(names.len(), 19, "the moved ones pair among themselves");
        assert!(names.iter().all(|n| picked.contains(n)));
    }
    assert!(most(&pool, "unit_id").await <= 20);
    assert!(most(&pool, "other_id").await <= 40);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_dirty")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the refills settled");
}

/// A unit that goes (out of the window) leaves the units that named it to refill their lists.
#[sqlx::test(migrations = "../../migrations")]
async fn a_unit_that_goes_leaves_its_neighbours_to_refill(pool: PgPool) {
    let start = soon();
    let mut crowd = vec![];
    for n in 0..22 {
        crowd.push(
            event(
                &pool,
                &format!("https://example.org/crowd/{n}"),
                "Bitcoin Meetup Wattwil",
                start,
                Some(WATTWIL),
            )
            .await,
        );
    }
    pass(&pool, &Config::default()).await;
    let first = stored(&pool, &crowd[0]).await;
    assert_eq!(first.len(), 20);
    // One the first names moves out of the window (more than a year ahead): its unit goes.
    let n = crowd.iter().position(|c| *c == first[0]).unwrap();
    event(
        &pool,
        &format!("https://example.org/crowd/{n}"),
        "Bitcoin Meetup Wattwil",
        Utc::now() + Duration::days(400),
        Some(WATTWIL),
    )
    .await;
    pass(&pool, &Config::default()).await;
    let now = stored(&pool, &crowd[0]).await;
    assert!(!now.contains(&first[0]));
    assert_eq!(now.len(), 20, "it refilled from the one it did not name");
}

/// A search page reads the pairs and the revision its ETag hashes in one snapshot: a page that
/// read before a change carries the old revision with the old pairs, never the new revision (a
/// sequence moves outside the snapshot, and the next page would be answered 304 with old hints).
#[sqlx::test(migrations = "../../migrations")]
async fn a_page_reads_the_pairs_and_the_revision_from_one_snapshot(pool: PgPool) {
    let start = soon();
    event(
        &pool,
        "https://example.org/a",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let b_uri = "https://example.org/b";
    let b = event(&pool, b_uri, "Bitcoin Meetup Wattwil", start, Some(WATTWIL)).await;
    pass(&pool, &Config::default()).await;
    let seen = format!("SELECT (SELECT count(*) FROM same_event),{}", api::REVISION);
    // A page's snapshot, taken before the change.
    let mut page = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *page)
        .await
        .unwrap();
    let before: (i64, Value) = sqlx::query_as(&seen).fetch_one(&mut *page).await.unwrap();
    assert_eq!(before.0, 2);
    // The second event moves three hours and is read: its pairs go, the revision moves.
    event(
        &pool,
        b_uri,
        "Bitcoin Meetup Wattwil",
        start + Duration::hours(3),
        Some(WATTWIL),
    )
    .await;
    assert_eq!(same_event::read(&pool, &b).await.unwrap(), 1);
    let again: (i64, Value) = sqlx::query_as(&seen).fetch_one(&mut *page).await.unwrap();
    assert_eq!(again, before, "the old pairs come with the old revision");
    page.commit().await.unwrap();
    let after: (i64, Value) = sqlx::query_as(&seen).fetch_one(&pool).await.unwrap();
    assert_eq!(after.0, 0);
    assert_ne!(after.1, before.1);
}

/// A crowd of one event's pages, saved and read in any order.
async fn crowd(
    pool: &PgPool,
    name: &str,
    start: DateTime<Utc>,
    at: &Point,
    n: usize,
) -> Vec<String> {
    let mut ids = vec![];
    for i in 0..n {
        ids.push(
            event(
                pool,
                &format!("https://example.org/{}/{i}", name.replace(' ', "-")),
                name,
                start,
                Some(at.clone()),
            )
            .await,
        );
    }
    ids
}

/// Every unit of a crowd has a hint once the crowd is read, whatever the order the units were read
/// in: a unit read early names the few already there; one read late passes over the units already
/// named by forty and names those with room, so the cap pushes nothing out that is not replaced,
/// and what it pushes out is refilled.
#[sqlx::test(migrations = "../../migrations")]
async fn a_crowd_read_in_any_order_leaves_no_unit_without_a_hint(pool: PgPool) {
    let config = Config::default();
    let start = soon();
    let zurich = Point {
        lat: 47.3769,
        lon: 8.5417,
    };
    let mut ascending = crowd(&pool, "Bitcoin Meetup Wattwil", start, &WATTWIL, 101).await;
    ascending.sort();
    let mut descending = crowd(
        &pool,
        "Lightning Meetup Zurich",
        start + Duration::days(1),
        &zurich,
        101,
    )
    .await;
    descending.sort();
    descending.reverse();
    let mut shuffled = crowd(
        &pool,
        "Nostr Meetup Zurich",
        start + Duration::days(2),
        &zurich,
        101,
    )
    .await;
    shuffled.sort();
    // A fixed shuffle (an LCG), so a failure is reproducible.
    let mut seed = 42u64;
    for i in (1..shuffled.len()).rev() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        shuffled.swap(i, (seed >> 33) as usize % (i + 1));
    }
    for order in [&ascending, &descending, &shuffled] {
        for id in order.iter() {
            same_event::read(&pool, id).await.unwrap();
        }
    }
    // The queue settles the refills.
    pass(&pool, &config).await;
    for (name, order) in [
        ("ascending", &ascending),
        ("descending", &descending),
        ("shuffled", &shuffled),
    ] {
        for id in order.iter() {
            let hints = stored(&pool, id).await.len();
            assert!(hints >= 1, "{name}: {id} has no hint");
        }
    }
    assert_eq!(most(&pool, "unit_id").await, 20);
    assert!(most(&pool, "other_id").await <= 40);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_dirty")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the refills settled");
}

/// An event somebody only previewed, which nobody references, is named by no other event's card;
/// its own card names the others.
#[sqlx::test(migrations = "../../migrations")]
async fn an_event_only_previewed_is_not_named(pool: PgPool) {
    let public = event(
        &pool,
        "https://example.org/meetup",
        "Bitcoin Meetup Wattwil",
        soon(),
        Some(WATTWIL),
    )
    .await;
    let draft = event(
        &pool,
        "https://example.com/meetup",
        "Bitcoin Meetup Wattwil",
        soon(),
        Some(WATTWIL),
    )
    .await;
    pass(&pool, &Config::default()).await;
    assert_eq!(named(&card(&pool, &public).await), [draft.as_str()]);
    sqlx::query("DELETE FROM reference WHERE resource_id=$1")
        .bind(&draft)
        .execute(&pool)
        .await
        .unwrap();
    assert!(named(&card(&pool, &public).await).is_empty());
    assert_eq!(named(&card(&pool, &draft).await), [public.as_str()]);
}

/// Resources deleted as orphans take their units and pairs with them (the cascade); the units that
/// named them are marked before, and refill.
#[sqlx::test(migrations = "../../migrations")]
async fn deleted_orphans_leave_their_neighbours_to_refill(pool: PgPool) {
    let config = Config::default();
    let crowd = crowd(&pool, "Bitcoin Meetup Wattwil", soon(), &WATTWIL, 101).await;
    pass(&pool, &config).await;
    let picked = stored(&pool, &crowd[0]).await;
    assert_eq!(picked.len(), 20);
    sqlx::query("DELETE FROM reference WHERE resource_id=ANY($1)")
        .bind(&picked)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET orphaned_at=now()-interval '30 days' WHERE id=ANY($1)")
        .bind(&picked)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(changes::delete_orphans(&pool, 7).await.unwrap(), 20);
    let units: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_unit")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(units, 81);
    pass(&pool, &config).await;
    for id in crowd.iter().filter(|id| !picked.contains(id)) {
        assert!(!stored(&pool, id).await.is_empty(), "{id} lost its hint");
    }
    assert!(most(&pool, "other_id").await <= 40);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_dirty")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "the refills settled");
}

/// The sweep drops expired units a batch at a time, each batch its own transaction, and the units
/// that named them are marked to refill.
#[sqlx::test(migrations = "../../migrations")]
async fn expired_units_are_dropped_in_bounded_batches(pool: PgPool) {
    let live = event(
        &pool,
        "https://example.org/live",
        "Bitcoin Meetup Wattwil",
        soon(),
        Some(WATTWIL),
    )
    .await;
    // Another page, far away: ten of its units started three days ago, all named by the live one.
    let old = event(
        &pool,
        "https://example.org/old",
        "Bitcoin Meetup Berlin",
        soon(),
        Some(Point {
            lat: 52.52,
            lon: 13.405,
        }),
    )
    .await;
    pass(&pool, &Config::default()).await;
    sqlx::query("INSERT INTO same_event_unit(unit_id,resource_id,fingerprint,start_at,name_key,numbers,all_day) \
        SELECT 'expired/'||i,$1,'f',now()-interval '3 days','bitcoin meetup wattwil','{}',false FROM generate_series(1,10) i")
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO same_event(unit_id,other_id,score) SELECT $1,'expired/'||i,1 FROM generate_series(1,10) i")
        .bind(&live)
        .execute(&pool)
        .await
        .unwrap();
    // And paired among themselves (a ring), as a crowd's pages are: a batch drops paired units.
    sqlx::query("INSERT INTO same_event(unit_id,other_id,score) SELECT 'expired/'||i,'expired/'||(i%10+1),1 FROM generate_series(1,10) i")
        .execute(&pool)
        .await
        .unwrap();
    let revision = || async {
        sqlx::query_scalar::<_, i64>("SELECT revision FROM search_revision")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = revision().await;
    assert_eq!(same_event::drop_expired(&pool, 3).await.unwrap(), 10);
    assert_eq!(revision().await - before, 4, "3+3+3+1: four transactions");
    let units: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_unit")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(units, 2, "the live one and the old page's own unit stay");
    let pool_ref = &pool;
    let marked = |id: String| async move {
        sqlx::query_as::<_, (String, bool)>("SELECT fingerprint,EXISTS(SELECT 1 FROM same_event_dirty d WHERE d.resource_id=u.resource_id) FROM same_event_unit u WHERE resource_id=$1")
            .bind(id)
            .fetch_one(pool_ref)
            .await
            .unwrap()
    };
    let (fingerprint, queued) = marked(live.clone()).await;
    assert!(fingerprint.starts_with("refill:"), "{fingerprint}");
    assert!(queued, "the live one's resource is queued");
    // The old page's own unit named nothing (its expired units named each other round a ring,
    // so a batch may queue the page for one dropped in an earlier batch).
    let (fingerprint, _) = marked(old.clone()).await;
    assert!(!fingerprint.starts_with("refill:"), "{fingerprint}");
    assert_eq!(same_event::drop_expired(&pool, 3).await.unwrap(), 0);
}

/// Two events paired with each other that expire together are both dropped by the sweep (one
/// statement; a trigger that updated the one while the statement deleted the other aborted it),
/// and the units that named them refill.
#[sqlx::test(migrations = "../../migrations")]
async fn paired_units_that_expire_together_are_dropped_by_the_sweep(pool: PgPool) {
    let start = soon();
    let ids = crowd(&pool, "Bitcoin Meetup Wattwil", start, &WATTWIL, 3).await;
    for id in &ids {
        same_event::read(&pool, id).await.unwrap();
    }
    assert_eq!(most(&pool, "unit_id").await, 2, "each names the two others");
    // Time passes for two of them (their stored start is three days back), unseen by the pass.
    let gone: Vec<String> = ids[..2].to_vec();
    sqlx::query(
        "UPDATE same_event_unit SET start_at=now()-interval '3 days' WHERE resource_id=ANY($1)",
    )
    .bind(&gone)
    .execute(&pool)
    .await
    .unwrap();
    same_event::sweep(&pool, &Config::default()).await.unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT resource_id FROM same_event_unit")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, vec![ids[2].clone()], "both expired units went");
    assert!(
        stored(&pool, &ids[2]).await.is_empty(),
        "its pairs went with them"
    );
    let (fingerprint, queued): (String, bool) = sqlx::query_as("SELECT fingerprint,EXISTS(SELECT 1 FROM same_event_dirty d WHERE d.resource_id=u.resource_id) FROM same_event_unit u")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        fingerprint.starts_with("refill:") && queued,
        "the survivor refills: {fingerprint}"
    );
}

/// A pass that pairs with an orphan's unit while the cleanup runs: the cleanup finds the unit
/// held and leaves the orphan for its next run, without waiting; that run locks the orphan's units
/// before it collects their namers, so the pass's pair (committed by then) is seen and its owner
/// marked. Without the lock the cascade could take a pair unseen and the owner would keep an
/// empty list for good.
#[sqlx::test(migrations = "../../migrations")]
async fn an_orphan_deleted_while_a_pass_pairs_with_it_leaves_the_partner_to_refill(pool: PgPool) {
    let start = soon();
    // Two events that do not pair (different names), each with a unit.
    let live = event(
        &pool,
        "https://example.org/live",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let orphan = event(
        &pool,
        "https://example.org/orphan",
        "Chess Evening Bern",
        start,
        Some(Point {
            lat: 46.948,
            lon: 7.447,
        }),
    )
    .await;
    pass(&pool, &Config::default()).await;
    assert!(stored(&pool, &live).await.is_empty());
    sqlx::query("DELETE FROM reference WHERE resource_id=$1")
        .bind(&orphan)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET orphaned_at=now()-interval '30 days' WHERE id=$1")
        .bind(&orphan)
        .execute(&pool)
        .await
        .unwrap();
    // A pass mid-flight: it has written the pair both ways and not committed yet (its FK checks
    // hold the orphan's unit FOR KEY SHARE).
    let mut pairing = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO same_event(unit_id,other_id,score) VALUES($1,$2,1),($2,$1,1)")
        .bind(&live)
        .bind(&orphan)
        .execute(&mut *pairing)
        .await
        .unwrap();
    // The orphan delete starts and waits on that lock.
    // The cleanup leaves the orphan the pass is pairing with for its next run, without waiting.
    let first = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        changes::delete_orphans(&pool, 7),
    )
    .await
    .expect("the cleanup never waits for the pass")
    .unwrap();
    assert_eq!(first, 0);
    pairing.commit().await.unwrap();
    assert_eq!(changes::delete_orphans(&pool, 7).await.unwrap(), 1);
    let (fingerprint, queued): (String, bool) = sqlx::query_as(
        "SELECT fingerprint,EXISTS(SELECT 1 FROM same_event_dirty d WHERE d.resource_id=u.resource_id) FROM same_event_unit u WHERE resource_id=$1",
    )
    .bind(&live)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        fingerprint.starts_with("refill:"),
        "the partner is marked: {fingerprint}"
    );
    assert!(queued);
    assert!(
        stored(&pool, &live).await.is_empty(),
        "the pair went with the orphan"
    );
}

/// A dense crowd read as it arrives (each event read when only those before it are units, in id
/// order: the worst case, the ring wraps to the full ones first): a read examines at most `SCAN`
/// candidates, with room or not, so its work is bounded however large the crowd. A read that ran
/// out with room left stopped at the unit it examined last and is due again; the later read
/// keeps the pairs it has and goes on from there, until every event names twenty.
#[sqlx::test(migrations = "../../migrations")]
async fn a_read_in_a_dense_crowd_examines_a_bounded_number_of_candidates(pool: PgPool) {
    let mut ids = crowd(&pool, "Bitcoin Meetup Wattwil", soon(), &WATTWIL, 301).await;
    ids.sort();
    let mut most_examined = 0;
    let mut stopped = vec![];
    let mut partial: Option<(String, Vec<String>)> = None;
    for id in &ids {
        let (_, examined) = same_event::read_examined(&pool, id).await.unwrap();
        assert!(
            examined as i64 <= same_event::SCAN,
            "{id}: examined {examined}"
        );
        most_examined = most_examined.max(examined);
        let pairs = stored(&pool, id).await;
        let stopped_at: Option<String> =
            sqlx::query_scalar("SELECT scan_after FROM same_event_unit WHERE resource_id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        if examined as i64 == same_event::SCAN && pairs.len() < 20 {
            assert!(stopped_at.is_some(), "{id}: ran out and did not stop");
            stopped.push(id.clone());
            if !pairs.is_empty() && partial.is_none() {
                partial = Some((id.clone(), pairs));
            }
        } else {
            assert!(
                stopped_at.is_none(),
                "{id}: stopped with {} pairs after {examined}",
                pairs.len()
            );
        }
    }
    assert_eq!(
        most_examined as i64,
        same_event::SCAN,
        "the late reads ran out"
    );
    assert!(stopped.len() > 100, "{} stopped", stopped.len());
    let marked: Vec<String> = sqlx::query_scalar(
        "SELECT resource_id FROM same_event_unit WHERE scan_after IS NOT NULL AND fingerprint LIKE 'refill:%' ORDER BY resource_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        marked, stopped,
        "the reads that stopped are marked, no other"
    );
    let (id, kept) = partial.expect("a read took some pairs before it ran out");
    pass(&pool, &Config::default()).await;
    for id in &ids {
        assert!(!stored(&pool, id).await.is_empty(), "{id} has no hint");
    }
    assert_eq!(most(&pool, "unit_id").await, 20);
    assert!(most(&pool, "other_id").await <= 40);
    let now = stored(&pool, &id).await;
    assert!(
        kept.iter().all(|k| now.contains(k)),
        "{id} kept {kept:?}, has {now:?}"
    );
    let (due, stopped): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM same_event_dirty),(SELECT count(*) FROM same_event_unit WHERE scan_after IS NOT NULL)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((due, stopped), (0, 0), "every read ended");
}

/// The caps are the operator's: with `limits.same_event_incoming_kept = 3`, the pass leaves no
/// unit named by more than three (so in a crowd of twelve the units read after the first three
/// find every other full and name none: a cap that small is the operator's choice), and with
/// `limits.same_event_drop_batch = 2` the sweep drops five expired units in three transactions.
#[sqlx::test(migrations = "../../migrations")]
async fn the_caps_come_from_the_limits(pool: PgPool) {
    let config = Config::from_value(
        serde_json::json!({"limits": {"same_event_incoming_kept": 3, "same_event_drop_batch": 2}}),
    )
    .unwrap();
    assert_eq!(config.event.hint_incoming_kept, 3);
    assert_eq!(config.event.hint_drop_batch, 2);
    let mut ids = crowd(&pool, "Bitcoin Meetup Wattwil", soon(), &WATTWIL, 12).await;
    ids.sort();
    pass(&pool, &config).await;
    assert_eq!(most(&pool, "other_id").await, 3, "named by at most three");
    let mut with = 0;
    for id in &ids {
        if !stored(&pool, id).await.is_empty() {
            with += 1;
        }
    }
    assert!((3..12).contains(&with), "{with} units with a hint");
    assert_eq!(same_event::sweep(&pool, &config).await.unwrap(), 0);
    // Five units that started three days ago, named by none: the sweep drops them two to a
    // transaction, and each transaction that drops any moves the search revision once.
    sqlx::query("INSERT INTO same_event_unit(unit_id,resource_id,fingerprint,start_at,name_key,numbers,all_day) \
        SELECT 'expired/'||i,$1,'f',now()-interval '3 days','bitcoin meetup wattwil','{}',false FROM generate_series(1,5) i")
        .bind(&ids[0])
        .execute(&pool)
        .await
        .unwrap();
    let revision = || async {
        sqlx::query_scalar::<_, i64>("SELECT revision FROM search_revision")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = revision().await;
    assert_eq!(same_event::sweep(&pool, &config).await.unwrap(), 0);
    assert_eq!(revision().await - before, 3, "2+2+1: three transactions");
    let expired: i64 =
        sqlx::query_scalar("SELECT count(*) FROM same_event_unit WHERE unit_id LIKE 'expired/%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(expired, 0);
    assert!(
        Config::from_value(serde_json::json!({"limits": {"same_event_incoming_kept": 0}})).is_err()
    );
}

/// `n` units of one event at `start` and `at`, as reads of `n` pages would store them, written
/// straight to the table (a crowd of thousands in a moment), their ids `prefix` repeated and a
/// number, so where they stand in the ring (after or before an event's own id) is chosen.
async fn units(
    pool: &PgPool,
    prefix: char,
    n: usize,
    start: DateTime<Utc>,
    at: &Point,
) -> Vec<String> {
    let ids: Vec<String> = (0..n)
        .map(|i| format!("{}{i:04x}", prefix.to_string().repeat(28)))
        .collect();
    sqlx::query("INSERT INTO resource(id,uri) SELECT id,'https://example.org/'||id FROM unnest($1::text[]) AS t(id)")
        .bind(&ids)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO same_event_unit(unit_id,resource_id,fingerprint,start_at,name_key,numbers,point,all_day) \
         SELECT id,id,'stored',$2,same_event_name('Bitcoin Meetup Wattwil'),same_event_numbers('Bitcoin Meetup Wattwil'),ST_SetSRID(ST_MakePoint($3,$4),4326),false \
         FROM unnest($1::text[]) AS t(id)",
    )
    .bind(&ids)
    .bind(start)
    .bind(at.lon)
    .bind(at.lat)
    .execute(pool)
    .await
    .unwrap();
    ids
}

/// The position a read stopped at.
async fn stopped_at(pool: &PgPool, id: &str) -> Option<(String, DateTime<Utc>)> {
    sqlx::query_as("SELECT scan_after,scan_after_start FROM same_event_unit WHERE unit_id=$1 AND scan_after IS NOT NULL")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// A read that stopped in a crowd (every candidate full) goes on from its position while the
/// event's values hold; once the event changes, the read starts over: the position was taken
/// round the old start, and a candidate that moved with the event may now lie before it. Here the
/// event and one of the crowd move three hours later, and the next read pairs them. (Gone on from
/// the stale position, the read would look between it and the event's new place only, find
/// nothing, and never look again, its fingerprint current.)
#[sqlx::test(migrations = "../../migrations")]
async fn a_changed_event_starts_its_read_over_not_from_where_it_stopped(pool: PgPool) {
    let start = soon();
    let me = event(
        &pool,
        "https://example.org/mine",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    // A crowd of a hundred after the event in the ring, each named by forty that rank above it
    // (the namers are ten days off: no candidates themselves).
    let crowd = units(&pool, 'f', 100, start, &WATTWIL).await;
    let namers = units(&pool, '0', 40, start + Duration::days(10), &WATTWIL).await;
    sqlx::query("INSERT INTO same_event(unit_id,other_id,score) SELECT n,c,1 FROM unnest($1::text[]) AS a(n),unnest($2::text[]) AS b(c)")
        .bind(&namers)
        .bind(&crowd)
        .execute(&pool)
        .await
        .unwrap();
    let (_, examined) = same_event::read_examined(&pool, &me).await.unwrap();
    assert_eq!(examined as i64, same_event::SCAN);
    assert!(stored(&pool, &me).await.is_empty(), "the crowd is full");
    assert_eq!(
        stopped_at(&pool, &me).await,
        Some((crowd[99].clone(), start)),
        "stopped at the crowd's last"
    );
    // The event and one of the crowd move three hours later (the crowd's one as a read of its
    // page would leave it: at the new start, the pairs naming it gone).
    let moved = &crowd[10];
    sqlx::query("UPDATE same_event_unit SET start_at=start_at+interval '3 hours',fingerprint='moved' WHERE unit_id=$1")
        .bind(moved)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM same_event WHERE other_id=$1")
        .bind(moved)
        .execute(&pool)
        .await
        .unwrap();
    event(
        &pool,
        "https://example.org/mine",
        "Bitcoin Meetup Wattwil",
        start + Duration::hours(3),
        Some(WATTWIL),
    )
    .await;
    let (_, examined) = same_event::read_examined(&pool, &me).await.unwrap();
    assert_eq!(stored(&pool, &me).await, vec![moved.clone()]);
    assert_eq!(
        examined, 1,
        "the one at the new start; the crowd is three hours off"
    );
    assert_eq!(stopped_at(&pool, &me).await, None, "the read ended");
}

/// The rows of `same_event_unit` read so far by any scan, and the entries its start index
/// returned, on `one` connection's statistics.
async fn visited(one: &PgPool) -> (i64, i64) {
    sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(one)
        .await
        .unwrap();
    sqlx::query_as(
        "SELECT (SELECT coalesce(seq_tup_read,0)+coalesce(idx_tup_fetch,0) FROM pg_stat_user_tables WHERE relname='same_event_unit'),\
         (SELECT coalesce(idx_tup_read,0) FROM pg_stat_user_indexes WHERE indexrelname='same_event_unit_start_idx')",
    )
    .fetch_one(one)
    .await
    .unwrap()
}

/// A read in a dense crowd does as much work in the database as it examines: each segment of the
/// ring is a cursor over the start index, fetched as far as may still be examined, so a read
/// among three thousand pages of one event (two thousand after it in the ring, a thousand
/// before) takes a hundred entries from the start index and visits those hundred candidates a
/// few times each by their keys (walked, held, and the pairs' checks), its own row, and none of
/// the rest of the crowd. (Taken from the crowd ordered round the ring and cut to a hundred
/// after, it would visit and sort every one of them.) Counted on one connection's statistics.
#[sqlx::test(migrations = "../../migrations")]
async fn a_read_in_a_dense_crowd_visits_its_candidates_and_none_of_the_rest(pool: PgPool) {
    let start = soon();
    let me = event(
        &pool,
        "https://example.org/mine",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    units(&pool, 'f', 2000, start, &WATTWIL).await;
    units(&pool, '0', 1000, start, &WATTWIL).await;
    let one = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let (rows_before, walked_before) = visited(&one).await;
    let (_, examined) = same_event::read_examined(&one, &me).await.unwrap();
    let (rows_after, walked_after) = visited(&one).await;
    let (rows, walked) = (rows_after - rows_before, walked_after - walked_before);
    assert_eq!(examined as i64, same_event::SCAN);
    assert_eq!(stored(&pool, &me).await.len(), 20);
    assert_eq!(stopped_at(&pool, &me).await, None, "its list full");
    assert_eq!(
        walked,
        same_event::SCAN,
        "entries of the start index for a hundred examined"
    );
    assert!(
        rows <= 3 * same_event::SCAN,
        "{rows} rows of same_event_unit visited for a hundred examined"
    );
}

/// `n` units named `name` at `at`, written straight to the table as `units` writes them: the
/// first starts at `start`, each next one `step_secs` later, so they stand in the ring in the
/// order of the ids returned (`prefix` repeated and a number).
#[allow(clippy::too_many_arguments)]
async fn units_named(
    pool: &PgPool,
    prefix: char,
    n: usize,
    name: &str,
    start: DateTime<Utc>,
    step_secs: i64,
    at: &Point,
    all_day: bool,
    tz: Option<&str>,
) -> Vec<String> {
    let ids: Vec<String> = (0..n)
        .map(|i| format!("{}{i:04x}", prefix.to_string().repeat(28)))
        .collect();
    sqlx::query("INSERT INTO resource(id,uri) SELECT id,'https://example.org/'||id FROM unnest($1::text[]) AS t(id)")
        .bind(&ids)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO same_event_unit(unit_id,resource_id,fingerprint,start_at,name_key,numbers,point,all_day,tz) \
         SELECT id,id,'stored',$2::timestamptz+(n-1)*$3::bigint*interval '1 second',same_event_name($4),same_event_numbers($4),ST_SetSRID(ST_MakePoint($5,$6),4326),$7,$8 \
         FROM unnest($1::text[]) WITH ORDINALITY AS t(id,n)",
    )
    .bind(&ids)
    .bind(start)
    .bind(step_secs)
    .bind(name)
    .bind(at.lon)
    .bind(at.lat)
    .bind(all_day)
    .bind(tz)
    .execute(pool)
    .await
    .unwrap();
    ids
}

/// A read among units that are no candidates visits a bounded number of them (`same_event::WALK`,
/// ten times the candidates it examines at most), stops at the last one visited and goes on from
/// there in the next read, so a candidate beyond them is found a few reads later and none is
/// lost. A timed event's read takes the units starting within five minutes of it first (those
/// exactly five minutes off too): a timed candidate is found by the first read, however many
/// other events start within fifty hours. Counted on one connection's statistics, as the dense
/// crowd's read is.
#[sqlx::test(migrations = "../../migrations")]
async fn a_read_among_units_that_are_no_candidates_visits_a_bounded_number(pool: PgPool) {
    use chrono::TimeZone;
    // `same_event::WALK`.
    const WALK: i64 = 10 * same_event::SCAN;
    let one = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let at_three = |days: i64| {
        let day = (Utc::now() + Duration::days(days)).date_naive();
        Utc.from_utc_datetime(&day.and_hms_opt(3, 0, 0).unwrap())
    };
    let zurich = Point {
        lat: 47.3769,
        lon: 8.5417,
    };

    // A timed event at 03:00 UTC. The same event on three other pages, five and two minutes
    // earlier and five minutes later; 2,500 other events from an hour later on, a second apart;
    // and beyond them an all-day listing of the same event on the same date (in Honolulu, where
    // that date begins at 10:00 UTC).
    let start = at_three(17);
    let me = event(
        &pool,
        "https://example.org/mine",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let mut near = units_named(
        &pool,
        'b',
        2,
        "Bitcoin Meetup Wattwil",
        start - Duration::seconds(same_event::SECONDS),
        180,
        &WATTWIL,
        false,
        None,
    )
    .await;
    near.extend(
        units_named(
            &pool,
            '1',
            1,
            "Bitcoin Meetup Wattwil",
            start + Duration::seconds(same_event::SECONDS),
            0,
            &WATTWIL,
            false,
            None,
        )
        .await,
    );
    near.sort();
    let others_start = start + Duration::hours(1);
    let others = units_named(
        &pool,
        'a',
        2500,
        "Lightning Workshop Zurich",
        others_start,
        1,
        &zurich,
        false,
        None,
    )
    .await;
    let listing = units_named(
        &pool,
        'c',
        1,
        "Bitcoin Meetup Wattwil",
        start + Duration::hours(7),
        0,
        &WATTWIL,
        true,
        Some("Pacific/Honolulu"),
    )
    .await;
    let other_at = |i: usize| {
        Some((
            others[i].clone(),
            others_start + Duration::seconds(i as i64),
        ))
    };

    // The pairs stored, in id order.
    let pairs = |id: String| {
        let pool = pool.clone();
        async move {
            let mut pairs = stored(&pool, &id).await;
            pairs.sort();
            pairs
        }
    };

    // The first read: the three within five minutes, then the others as far as the bound.
    let (_, walked_before) = visited(&one).await;
    let (_, examined) = same_event::read_examined(&one, &me).await.unwrap();
    let (_, walked_after) = visited(&one).await;
    let walked = walked_after - walked_before;
    assert!(
        walked <= WALK + same_event::SCAN,
        "{walked} entries of the start index for one read among {} units",
        others.len() + 4
    );
    assert_eq!(examined, 3, "the three within five minutes");
    assert_eq!(pairs(me.clone()).await, near);
    assert_eq!(
        stopped_at(&pool, &me).await,
        other_at(WALK as usize - 4),
        "stopped at the last unit visited: the three and 997 others"
    );
    let marked: bool = sqlx::query_scalar(
        "SELECT fingerprint LIKE 'refill:%' FROM same_event_unit WHERE unit_id=$1",
    )
    .bind(&me)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(marked, "a read that stopped is read again");
    // The second goes on from there, a thousand further, and keeps its pairs.
    let (_, examined) = same_event::read_examined(&pool, &me).await.unwrap();
    assert_eq!(examined, 0);
    assert_eq!(pairs(me.clone()).await, near);
    assert_eq!(
        stopped_at(&pool, &me).await,
        other_at(2 * WALK as usize - 4)
    );
    // The third reaches the all-day listing beyond the others and the end of the ring.
    let (_, examined) = same_event::read_examined(&pool, &me).await.unwrap();
    assert_eq!(examined, 1, "the all-day listing");
    let mut all = near.clone();
    all.extend(listing.clone());
    all.sort();
    assert_eq!(pairs(me.clone()).await, all);
    assert_eq!(stopped_at(&pool, &me).await, None, "the read ended");

    // An all-day event ten days later: its candidates may start anywhere within fifty hours, so
    // its read walks them all, a thousand a read. 1,200 other events from 01:00 UTC on, and the
    // same event at 20:00 UTC on another page.
    let midnight = at_three(27) - Duration::hours(3);
    let mut doc = ResourceMeta::new("https://example.org/all-day", "event_platform", 86400);
    doc.set_type("Event");
    doc.name = Some("Bitcoin Konferenz Wattwil".into());
    doc.start = Some(midnight);
    doc.event.all_day = Some(true);
    doc.location = Some(WATTWIL);
    let day = save(&pool, &doc).await;
    let crowd_start = midnight + Duration::hours(1);
    let crowd = units_named(
        &pool,
        'd',
        1200,
        "Lightning Workshop Zurich",
        crowd_start,
        1,
        &zurich,
        false,
        None,
    )
    .await;
    let evening = units_named(
        &pool,
        'e',
        1,
        "Bitcoin Konferenz Wattwil",
        midnight + Duration::hours(20),
        0,
        &WATTWIL,
        false,
        None,
    )
    .await;
    let (_, walked_before) = visited(&one).await;
    let (_, examined) = same_event::read_examined(&one, &day).await.unwrap();
    let (_, walked_after) = visited(&one).await;
    let walked = walked_after - walked_before;
    assert!(
        walked <= WALK + same_event::SCAN,
        "{walked} entries of the start index for one read among {} units",
        crowd.len() + 1
    );
    assert_eq!(examined, 0);
    assert!(stored(&pool, &day).await.is_empty());
    assert_eq!(
        stopped_at(&pool, &day).await,
        Some((
            crowd[WALK as usize - 1].clone(),
            crowd_start + Duration::seconds(WALK - 1)
        )),
        "stopped at the thousandth unit visited"
    );
    // The queue reads it again until its ring ends: the pair is found and nothing stays due.
    pass(&pool, &Config::default()).await;
    assert_eq!(stored(&pool, &day).await, evening);
    assert_eq!(stopped_at(&pool, &day).await, None, "the read ended");
    let (due, stopped): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM same_event_dirty),(SELECT count(*) FROM same_event_unit WHERE scan_after IS NOT NULL OR fingerprint LIKE 'refill:%')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((due, stopped), (0, 0), "every read ended");
}

/// A resource's entry in the pass's queue, if it has one (whether it is due now), and how many
/// of its units were read.
async fn entry(pool: &PgPool, id: &str) -> (Option<bool>, i64) {
    sqlx::query_as(
        "SELECT (SELECT next_attempt_at<=now() FROM same_event_dirty WHERE resource_id=$1),\
         (SELECT count(*) FROM same_event_unit WHERE resource_id=$1)",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A pass that runs out of its budget leaves what it claimed and did not read due again at once,
/// not held for the claim's lease: a feed with more dates than the budget, part read, and a page
/// the budget did not reach. The next passes read the rest.
#[sqlx::test(migrations = "../../migrations")]
async fn a_pass_out_of_budget_leaves_the_rest_due_at_once(pool: PgPool) {
    let config = Config::default();
    let start = soon();
    // A weekly meetup's feed: four dates, four units.
    let feed = "https://example.org/budget.ics";
    let ics = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:weekly\r\nDTSTART:{}\r\nRRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:Bitcoin Meetup Wattwil\r\nGEO:47.2991;9.0866\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        start.format("%Y%m%dT%H%M%SZ")
    );
    let parsed = calendar::parse(feed, ics.as_bytes(), &Default::default(), Utc::now()).unwrap();
    let feed_id = save(&pool, &parsed).await;
    // A budget of two units: half the feed is read, and it is due again at once.
    assert_eq!(same_event::drain(&pool, &config, 2).await.unwrap(), 1);
    assert_eq!(entry(&pool, &feed_id).await, (Some(true), 2));
    pass(&pool, &config).await;
    assert_eq!(entry(&pool, &feed_id).await, (None, 4));
    // Two pages of one event and a budget of one: the page read first is settled, the other is
    // not reached and is due again at once.
    let later = start + Duration::days(1);
    let pages = [
        event(
            &pool,
            "https://example.org/budget-a",
            "Lightning Meetup Wattwil",
            later,
            Some(WATTWIL),
        )
        .await,
        event(
            &pool,
            "https://example.org/budget-b",
            "Lightning Meetup Wattwil",
            later,
            Some(WATTWIL),
        )
        .await,
    ];
    assert_eq!(same_event::drain(&pool, &config, 1).await.unwrap(), 2);
    let mut entries = vec![entry(&pool, &pages[0]).await, entry(&pool, &pages[1]).await];
    entries.sort();
    assert_eq!(entries, [(None, 1), (Some(true), 0)]);
    pass(&pool, &config).await;
    assert_eq!(named(&card(&pool, &pages[0]).await), [pages[1].as_str()]);
}

/// The orphan cleanup never waits for a unit a pass holds: its refill of the units that named
/// the orphan passes over one a pass is writing (that pass reads its list anew), so a pass and
/// the cleanup that each hold the other's unit cannot deadlock through their refills. The unit
/// passed over is due again all the same.
#[sqlx::test(migrations = "../../migrations")]
async fn the_orphan_cleanup_never_waits_for_a_unit_a_pass_holds(pool: PgPool) {
    let start = soon();
    let held = event(
        &pool,
        "https://example.org/held",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    let orphan = event(
        &pool,
        "https://example.org/orphan",
        "Bitcoin Meetup Wattwil",
        start,
        Some(WATTWIL),
    )
    .await;
    pass(&pool, &Config::default()).await;
    assert_eq!(stored(&pool, &held).await, std::slice::from_ref(&orphan));
    sqlx::query("DELETE FROM reference WHERE resource_id=$1")
        .bind(&orphan)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET orphaned_at=now()-interval '30 days' WHERE id=$1")
        .bind(&orphan)
        .execute(&pool)
        .await
        .unwrap();
    // A pass: it has written the held unit with other values (as its upsert does) and has not
    // committed.
    let mut reading = pool.begin().await.unwrap();
    sqlx::query("UPDATE same_event_unit SET fingerprint='before' WHERE unit_id=$1")
        .bind(&held)
        .execute(&mut *reading)
        .await
        .unwrap();
    let deleted = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        changes::delete_orphans(&pool, 7),
    )
    .await
    .expect("the cleanup never waits for the pass")
    .unwrap();
    assert_eq!(deleted, 1);
    // The pass goes on: the pairs that named its unit went with the orphan, nothing to refill.
    let owners: Vec<String> =
        sqlx::query_scalar("DELETE FROM same_event WHERE other_id=$1 RETURNING unit_id")
            .bind(&held)
            .fetch_all(&mut *reading)
            .await
            .unwrap();
    assert!(owners.is_empty(), "{owners:?}");
    reading.rollback().await.unwrap();
    let queued: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM same_event_dirty WHERE resource_id=$1)")
            .bind(&held)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        queued,
        "the cleanup marks the held unit's event all the same"
    );
    pass(&pool, &Config::default()).await;
    assert!(
        stored(&pool, &held).await.is_empty(),
        "the orphan's pair went"
    );
}

/// A pass reading an event whose values changed drops its unit's own pairs, then those naming
/// it, and refills the units those named; the orphan cleanup deleting one of its partners drops
/// the orphan's pairs, then those naming it. They never deadlock: the cleanup takes the hint's
/// write lock, so it waits for the pass's transaction and then goes on. (Waiting for the pass's pair rows while the
/// pass waited for the cleanup's, or for marks the cleanup made first, one of the two failed with
/// a deadlock.) The pass is held right after it dropped its own pairs.
#[sqlx::test(migrations = "../../migrations")]
async fn a_changed_event_and_the_orphan_cleanup_never_deadlock_over_its_pairs(pool: PgPool) {
    const PAUSE: i64 = 23169;
    // Four alike: each names the three others.
    let crowd = crowd(&pool, "Bitcoin Meetup Wattwil", soon(), &WATTWIL, 4).await;
    pass(&pool, &Config::default()).await;
    let (me, orphan) = (&crowd[0], &crowd[1]);
    assert_eq!(stored(&pool, me).await.len(), 3);
    sqlx::query("DELETE FROM reference WHERE resource_id=$1")
        .bind(orphan)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET orphaned_at=now()-interval '30 days' WHERE id=$1")
        .bind(orphan)
        .execute(&pool)
        .await
        .unwrap();
    // Its values changed, as a new start would change them.
    sqlx::query("UPDATE same_event_unit SET fingerprint='before' WHERE unit_id=$1")
        .bind(me)
        .execute(&pool)
        .await
        .unwrap();
    common::pause_deletes(&pool, "same_event", "b1-pass", PAUSE).await;
    let reader = common::named_connection(&pool, "b1-pass").await;
    let mut held = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(PAUSE)
        .execute(&mut *held)
        .await
        .unwrap();
    let reading = {
        let me = me.clone();
        tokio::spawn(async move { same_event::read(&reader, &me).await })
    };
    common::lock_waiters_reach(&pool, 1, "the pass").await;
    // The cleanup waits for the pass's transaction (the hint's write lock), then goes on. It
    // looks for a deadlock only after a minute: a cycle is the pass's to find, and fails it.
    let cleanup = common::deadlock_check_after(&pool, "60s").await;
    let deleting = tokio::spawn(async move { changes::delete_orphans(&cleanup, 7).await });
    common::lock_waiters_reach(&pool, 2, "the cleanup").await;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(PAUSE)
        .execute(&mut *held)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), reading)
        .await
        .expect("the pass ends")
        .unwrap()
        .unwrap();
    let deleted = tokio::time::timeout(std::time::Duration::from_secs(20), deleting)
        .await
        .expect("the cleanup ends")
        .unwrap()
        .unwrap();
    assert_eq!(deleted, 1);
    pass(&pool, &Config::default()).await;
    let now = stored(&pool, me).await;
    assert_eq!(now.len(), 2, "{now:?}");
    assert!(!now.contains(orphan));
}

/// A transaction holding an event's unit (written with other values) and the orphan cleanup
/// deleting the event it was paired with both ways never deadlock through the cleanup's refill:
/// the refill passes over the held unit, marking it in `same_event_refill`, so the cleanup ends
/// and the writer then takes the hint's write lock. (A pass takes that lock before it writes;
/// the writer here takes it after, so a refill that waited would close a cycle.) (Waiting for the held unit
/// while holding that lock, the cleanup closed a cycle with the writer.) The cleanup looks for a
/// deadlock only after a minute, so a cycle is always the writer's to find and fails it: the
/// cleanup's retry of a deadlocked batch never hides one.
#[sqlx::test(migrations = "../../migrations")]
async fn a_changed_event_and_the_orphan_cleanup_never_deadlock_through_refill(pool: PgPool) {
    let crowd = crowd(&pool, "Bitcoin Meetup Wattwil", soon(), &WATTWIL, 2).await;
    pass(&pool, &Config::default()).await;
    let (me, orphan) = (&crowd[0], &crowd[1]);
    assert_eq!(stored(&pool, me).await, vec![orphan.clone()]);
    assert_eq!(stored(&pool, orphan).await, vec![me.clone()]);
    sqlx::query("DELETE FROM reference WHERE resource_id=$1")
        .bind(orphan)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET orphaned_at=now()-interval '30 days' WHERE id=$1")
        .bind(orphan)
        .execute(&pool)
        .await
        .unwrap();
    // The writer holds the unit, written with other values.
    let mut writing = pool.begin().await.unwrap();
    sqlx::query("UPDATE same_event_unit SET fingerprint='before' WHERE unit_id=$1")
        .bind(me)
        .execute(&mut *writing)
        .await
        .unwrap();
    // The cleanup: it deletes the orphan, then refills the unit that named it.
    let cleanup = common::deadlock_check_after(&pool, "60s").await;
    let deleting = tokio::spawn(async move { changes::delete_orphans(&cleanup, 7).await });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while !deleting.is_finished() && common::lock_waiters(&pool).await < 1 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the cleanup neither ends nor waits");
    // The writer goes on to the hint's write lock (`hints::lock`).
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(pinakes_core::locks::SAME_EVENT)
            .execute(&mut *writing),
    )
    .await
    .expect("the writer gets the lock")
    .expect("the writer is no deadlock's victim");
    writing.commit().await.unwrap();
    let deleted = tokio::time::timeout(std::time::Duration::from_secs(20), deleting)
        .await
        .expect("the cleanup ends")
        .unwrap()
        .unwrap();
    assert_eq!(deleted, 1);
    let marked: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_refill WHERE unit_id=$1")
        .bind(me)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(marked, 1, "the held unit is marked for its next read");
    assert!(stored(&pool, me).await.is_empty());
    pass(&pool, &Config::default()).await;
    assert!(
        stored(&pool, me).await.is_empty(),
        "nothing left to pair with"
    );
}

/// A refill that finds a unit held passes it over and leaves a mark in `same_event_refill`,
/// which outlives the holder: here another refill holds the unit and rolls back. The unit is
/// read again as a refill and fills the place the orphan left. (Without the mark, its
/// fingerprint read as current and its list stayed a pair short.)
#[sqlx::test(migrations = "../../migrations")]
async fn an_event_refill_mark_outlives_a_holder_that_rolls_back(pool: PgPool) {
    // 22 alike: each names 20 of the other 21.
    let crowd = crowd(&pool, "Bitcoin Meetup Wattwil", soon(), &WATTWIL, 22).await;
    pass(&pool, &Config::default()).await;
    let me = &crowd[0];
    let named = stored(&pool, me).await;
    assert_eq!(named.len(), 20);
    let orphan = &named[0];
    sqlx::query("DELETE FROM reference WHERE resource_id=$1")
        .bind(orphan)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET orphaned_at=now()-interval '30 days' WHERE id=$1")
        .bind(orphan)
        .execute(&pool)
        .await
        .unwrap();
    // Another refill holds the unit (it marked it) and will roll back.
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("UPDATE same_event_unit SET fingerprint='refill:'||fingerprint WHERE unit_id=$1")
        .bind(me)
        .execute(&mut *holder)
        .await
        .unwrap();
    let deleted = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        changes::delete_orphans(&pool, 7),
    )
    .await
    .expect("the cleanup never waits for the held unit")
    .unwrap();
    assert_eq!(deleted, 1);
    holder.rollback().await.unwrap();
    assert_eq!(stored(&pool, me).await.len(), 19, "the orphan's pair went");
    // Its own read, alone (the pass's reads of the others could mark it again).
    same_event::read(&pool, me).await.unwrap();
    let now = stored(&pool, me).await;
    assert_eq!(now.len(), 20, "the place is filled again: {now:?}");
    let marks: i64 = sqlx::query_scalar("SELECT count(*) FROM same_event_refill")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(marks, 0, "the read took the mark");
}

/// Makes `id` an orphan the cleanup deletes: no reference, orphaned long ago.
async fn orphan(pool: &PgPool, id: &str) {
    sqlx::query("DELETE FROM reference WHERE resource_id=$1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET orphaned_at=now()-interval '30 days' WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// An event that leaves the window drops its unit and refills the units that named it, while
/// the orphan cleanup deletes an event paired with both (held just before its deletes, past its
/// hint lock). They never deadlock: the drop takes the hint's write lock, so it waits for the
/// cleanup's transaction.
#[sqlx::test(migrations = "../../migrations")]
async fn an_event_that_drops_its_unit_beside_the_orphan_cleanup_never_deadlocks(pool: PgPool) {
    let crowd = crowd(&pool, "Bitcoin Meetup Wattwil", soon(), &WATTWIL, 3).await;
    pass(&pool, &Config::default()).await;
    let (dropped, gone, namer) = (crowd[0].clone(), crowd[1].clone(), crowd[2].clone());
    orphan(&pool, &gone).await;
    sqlx::query("UPDATE resource SET start_at=now()-interval '30 days' WHERE id=$1")
        .bind(&dropped)
        .execute(&pool)
        .await
        .unwrap();
    let reading = {
        let (pool, dropped) = (pool.clone(), dropped.clone());
        async move { same_event::read(&pool, &dropped).await }
    };
    let (cleaned, read) = common::beside_a_held_cleanup(&pool, 23172, reading).await;
    assert_eq!(cleaned.unwrap(), 1);
    read.unwrap();
    let units: Vec<String> = sqlx::query_scalar("SELECT unit_id FROM same_event_unit ORDER BY 1")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(units, std::slice::from_ref(&namer));
    pass(&pool, &Config::default()).await;
    assert!(stored(&pool, &namer).await.is_empty());
}

/// A pass whose values changed, in a crowd where each names twenty others (its trim drops pairs
/// of the units it names), beside the orphan cleanup held just before its deletes: they never
/// deadlock, as the pass waits for the cleanup's hint lock.
#[sqlx::test(migrations = "../../migrations")]
async fn a_trimming_event_pass_beside_the_orphan_cleanup_never_deadlocks(pool: PgPool) {
    let crowd = crowd(&pool, "Bitcoin Meetup Wattwil", soon(), &WATTWIL, 22).await;
    pass(&pool, &Config::default()).await;
    let (me, gone) = (crowd[0].clone(), stored(&pool, &crowd[0]).await[0].clone());
    orphan(&pool, &gone).await;
    sqlx::query("UPDATE same_event_unit SET fingerprint='before' WHERE unit_id=$1")
        .bind(&me)
        .execute(&pool)
        .await
        .unwrap();
    let reading = {
        let (pool, me) = (pool.clone(), me.clone());
        async move { same_event::read(&pool, &me).await }
    };
    let (cleaned, read) = common::beside_a_held_cleanup(&pool, 23173, reading).await;
    assert_eq!(cleaned.unwrap(), 1);
    read.unwrap();
    pass(&pool, &Config::default()).await;
    let now = stored(&pool, &me).await;
    assert_eq!(now.len(), 20, "{now:?}");
    assert!(!now.contains(&gone));
}

/// The daemon's same-event loop is this hint's: its sweep and its pass are counted as the
/// background loops `same_event_sweep` and `same_event`, and a failed one is logged from this
/// module as "same-event sweep will retry" or "same-event pass will retry".
#[sqlx::test(migrations = "../../migrations")]
async fn the_loop_runs_this_hints_sweep_and_pass_under_their_names(pool: PgPool) {
    let config = Config::default();
    assert_eq!(config.event.same_event_hint, SameEventHint::On);
    common::hint_loop_is_wired(
        &pool,
        "same_event_dirty",
        "same_event",
        "same-event",
        |pool, shutdown| same_event::run(pool, config.clone(), shutdown),
    )
    .await;
}
