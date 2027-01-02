//! Job postings: recorded career pages become JobPosting cards with their facts; a posting's
//! workplace is placed on the map, and search finds postings by place, remoteness and date posted,
//! leaving closed ones out unless asked.
use axum::{extract::Query, routing::get, Router};
use pinakes_core::{
    api::{self, AppState},
    config::{Config, EgressConfig, EventConfig, OsmConfig},
    model::ResourceMeta,
    resolver::{
        egress::{Egress, FetchOptions, Fetched, Transport},
        osm::OsmResolver,
        web::{self, WebResolver},
        Resolver,
    },
    store,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{collections::HashMap, io::Read, net::SocketAddr, sync::Arc};
mod common;
use common::PublicDns;

const ASHBY: &str = "https://jobs.ashbyhq.com/ashby/7458d4e9-da2e-47bd-98cb-adfda43d42b2";
const LEVER: &str = "https://jobs.lever.co/palantir/6ed76ce8-4156-4b60-b120-403538bd66cd";
const RIVER: &str = "https://bitcoinerjobs.com/job/1682142-staff-software-engineer-river";
const BATTERY: &str = "https://bitcoinerjobs.com/job/2563734-investment-associateanalyst-battery";

fn recorded(file: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/web/jobs/{file}",
        env!("CARGO_MANIFEST_DIR")
    );
    let bytes = std::fs::read(&path).unwrap();
    if !file.ends_with(".gz") {
        return bytes;
    }
    let mut out = vec![];
    flate2::read::GzDecoder::new(bytes.as_slice())
        .read_to_end(&mut out)
        .unwrap();
    out
}
fn page(uri: &str, body: Vec<u8>) -> Fetched {
    common::fetched(uri.parse().unwrap(), 200, "text/html".into(), body)
}
fn extracted(uri: &str, file: &str) -> ResourceMeta {
    web::extract(uri, &page(uri, recorded(file)), 3600)
        .unwrap()
        .doc
}

#[test]
fn career_pages_become_postings_with_their_facts() {
    let doc = extracted(ASHBY, "ashby-7458d4e9.html.gz");
    assert_eq!(doc.type_name, "JobPosting");
    assert_eq!(doc.name.as_deref(), Some("Engineering Manager - EU"));
    assert!(doc
        .description
        .as_deref()
        .unwrap()
        .starts_with("Hi 👋 I’m Colin"));
    assert!(!doc.description.as_deref().unwrap().contains('<'));
    assert_eq!(doc.start.unwrap().to_rfc3339(), "2024-03-04T00:00:00+00:00");
    assert_eq!(doc.end, None);
    let a = &doc.attributes;
    assert_eq!(a["hiring_organization"], "Ashby");
    assert_eq!(a["hiring_organization_url"], "https://www.ashbyhq.com/");
    assert_eq!(a["employment_type"], "FULL_TIME");
    assert_eq!(a["remote"], "true");
    assert!(a["remote_regions"].starts_with("Spain; Italy; Germany; Switzerland"));
    assert!(a["remote_regions"].ends_with("European Union"));
    assert_eq!(
        (
            &*a["salary_min"],
            &*a["salary_max"],
            &*a["salary_currency"],
            &*a["salary_unit"]
        ),
        ("150000", "250000", "EUR", "YEAR")
    );
    // One applies on the page itself (`directApply`).
    assert_eq!(a["apply_url"], ASHBY);
    // A remote posting's country alone is no workplace.
    assert!(doc.event.venue.is_none());

    let doc = extracted(RIVER, "bitcoinerjobs-1682142.html.gz");
    assert_eq!(doc.name.as_deref(), Some("Staff Software Engineer"));
    let a = &doc.attributes;
    assert_eq!(a["hiring_organization"], "River");
    assert_eq!(a["remote_regions"], "Anywhere");
    assert_eq!((&*a["salary_min"], &*a["salary_max"]), ("200000", "200000"));
    assert_eq!(a["salary_currency"], "USD");
    assert_eq!(a["valid_through"], "2026-11-07");
    assert_eq!(doc.end.unwrap().to_rfc3339(), "2026-11-08T00:00:00+00:00");

    let doc = extracted(BATTERY, "bitcoinerjobs-2563734.html.gz");
    assert_eq!(doc.name.as_deref(), Some("Investment Associate/Analyst"));
    assert!(!doc.attributes.contains_key("remote"));
    assert_eq!(doc.attributes["apply_url"], BATTERY);
    let venue = doc.event.venue.as_ref().unwrap();
    assert_eq!(venue.text, "Philadelphia, Pennsylvania, United States");
    assert_eq!(venue.address["city"], "Philadelphia");
    assert_eq!(venue.address["country"], "United States");

    let doc = extracted(LEVER, "lever-6ed76ce8.html.gz");
    assert_eq!(doc.name.as_deref(), Some("Administrative Business Partner"));
    assert_eq!(
        doc.attributes["hiring_organization"],
        "Palantir Technologies"
    );
    assert_eq!(doc.attributes["employment_type"], "FULL_TIME");
    assert_eq!(
        doc.event.venue.as_ref().unwrap().address["city"],
        "Singapore, Singapore"
    );
    let bounded = doc.clone().bounded(web::ATTRIBUTES).unwrap();
    assert_eq!(bounded.attributes, doc.attributes, "facts kept");
}

/// The recorded pages, and two made-up ones: a closed posting and a remote one in the future.
struct Pages;
#[async_trait::async_trait]
impl Transport for Pages {
    async fn get(&self, url: &url::Url, a: &[SocketAddr]) -> anyhow::Result<Fetched> {
        self.get_with(url, a, &FetchOptions::default()).await
    }
    async fn get_with(
        &self,
        url: &url::Url,
        _: &[SocketAddr],
        _: &FetchOptions,
    ) -> anyhow::Result<Fetched> {
        let body = match url.as_str() {
            ASHBY => recorded("ashby-7458d4e9.html.gz"),
            BATTERY => recorded("bitcoinerjobs-2563734.html.gz"),
            "https://jobs.example/closed" => format!(
                "<script type=\"application/ld+json\">{}</script>",
                json!({"@type": "JobPosting", "title": "Closed role", "datePosted": "2026-01-05",
                    "validThrough": "2026-02-01", "hiringOrganization": "Example",
                    "jobLocationType": "TELECOMMUTE"})
            )
            .into_bytes(),
            other => anyhow::bail!("no page for {other}"),
        };
        Ok(page(url.as_str(), body))
    }
}
async fn call(app: &Router, path: &str) -> (u16, Value) {
    common::get_from(app, "127.0.0.1:1111", path).await
}
fn ids(v: &Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn postings_are_placed_found_and_close(pool: PgPool) {
    // Nominatim knows Philadelphia as the one settlement of that name in Pennsylvania.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/search",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            assert_eq!(q["featureType"], "settlement");
            assert_eq!(q["city"], "Philadelphia");
            assert_eq!(q["state"], "Pennsylvania");
            assert_eq!(q["country"], "United States");
            axum::Json(
                serde_json::from_slice::<Value>(&recorded("nominatim-philadelphia.json")).unwrap(),
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let resolver = WebResolver {
        oembed_policy: Default::default(),
        cards: None,
        egress: Egress::with_backends(
            EgressConfig {
                host_requests_per_second: 1000.0,
                ..Default::default()
            },
            Arc::new(PublicDns),
            Arc::new(Pages),
        ),
        config: Default::default(),
        events: Some(Arc::new(pinakes_core::event::service::EventService {
            pool: pool.clone(),
            config: EventConfig::default(),
            osm: Arc::new(
                OsmResolver::new(
                    pool.clone(),
                    OsmConfig {
                        nominatim_url: format!("http://{addr}").into(),
                        requests_per_second: 1000.0,
                        ..Default::default()
                    },
                )
                .unwrap(),
            ),
        })),
    };
    // Battery's posting is valid through 2026-11-19; the search and the card read it against
    // the real clock, so it is stored closing 30 days from now, whenever the test runs.
    let open_until = (chrono::Utc::now() + chrono::Duration::days(30))
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    let mut saved = HashMap::new();
    for uri in [BATTERY, ASHBY, "https://jobs.example/closed"] {
        let mut doc = resolver.resolve(uri).await.unwrap();
        assert_eq!(doc.type_name, "JobPosting", "{uri}");
        if uri == BATTERY {
            assert_eq!(
                doc.end.map(|e| e.to_rfc3339()).as_deref(),
                Some("2026-11-20T00:00:00+00:00")
            );
            doc.end = Some(open_until);
        }
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        store::save_document(&pool, &id, 0, &doc).await.unwrap();
        sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag','jobs',$3,now())")
            .bind(&id)
            .bind("a".repeat(52))
            .bind(format!("/pub/app/tags/{id}"))
            .execute(&pool)
            .await
            .unwrap();
        saved.insert(uri, id);
    }
    server.abort();
    // The workplace's point is OpenStreetMap's, read from `osm_place`, never stored with the card.
    let stored: Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&saved[BATTERY])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(stored.get("location").is_none());
    assert_eq!(stored["venue"]["osm_id"], "relation/188022");

    let app = api::router(AppState::new(pool.clone(), Config::default()).unwrap());
    let (code, card) = call(&app, &format!("/v1/resources/{}", saved[BATTERY])).await;
    assert_eq!(code, 200, "{card}");
    assert_eq!(card["type"], "JobPosting");
    assert_eq!(card["point"]["lat"], 39.9527237);
    assert!(card["attribution"]
        .as_str()
        .unwrap()
        .contains("OpenStreetMap"));
    assert_eq!(card["start"], "2026-10-05T00:00:00Z");
    assert_eq!(
        card["end"],
        open_until.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    );
    let facts = &card["facts"];
    assert_eq!(facts["hiring_organization"], "Battery");
    assert_eq!(facts["employment_type"], "FULL_TIME");
    assert_eq!(facts["job_status"], "open");
    assert_eq!(
        card["venue"]["name"],
        "Philadelphia, Pennsylvania, United States"
    );

    // On the map.
    let (code, v) = call(
        &app,
        "/v1/search?type=JobPosting&near=39.95,-75.16&radius=20000",
    )
    .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(ids(&v), [saved[BATTERY].clone()]);
    // Remote or not; a closed posting is left out of both.
    let (_, v) = call(&app, "/v1/search?type=JobPosting&remote=true").await;
    assert_eq!(ids(&v), [saved[ASHBY].clone()]);
    let (_, v) = call(&app, "/v1/search?remote=false").await;
    assert_eq!(ids(&v), [saved[BATTERY].clone()]);
    // Closed postings only on request, and they say so.
    let (_, v) = call(&app, "/v1/search?tags=jobs").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 2);
    let (_, v) = call(
        &app,
        "/v1/search?tags=jobs&closed=true&remote=true&sort=start",
    )
    .await;
    let closed = saved["https://jobs.example/closed"].clone();
    assert_eq!(ids(&v), [saved[ASHBY].clone(), closed.clone()]);
    let (_, card) = call(&app, &format!("/v1/resources/{closed}")).await;
    assert_eq!(card["facts"]["job_status"], "closed");
    // By the date posted.
    let (_, v) = call(
        &app,
        "/v1/search?type=JobPosting&from=2026-10-01T00:00:00Z&to=2026-10-10T00:00:00Z",
    )
    .await;
    assert_eq!(ids(&v), [saved[BATTERY].clone()]);
    let (code, v) = call(&app, "/v1/search?remote=maybe").await;
    assert_eq!(code, 400, "{v}");
}

/// A Nominatim settlement hit, shaped like its jsonv2 answer.
fn settlement(id: i64, name: &str, country: &str, code: &str) -> Value {
    json!({"osm_type": "relation", "osm_id": id, "lat": "51.5", "lon": "-0.12",
        "category": "boundary", "type": "administrative", "addresstype": "city", "name": name,
        "display_name": format!("{name}, {country}"), "namedetails": {"name": name},
        "address": {"city": name, "country": country, "country_code": code}})
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_workplace_is_never_an_ambiguous_or_other_settlement(pool: PgPool) {
    // Two Springfields; one settlement under another name than the posting's town; and London,
    // United Kingdom for a posting in London, Canada.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/search",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            assert_eq!(q["featureType"], "settlement");
            let hits = match q["city"].as_str() {
                "Springfield" => json!([
                    settlement(1, "Springfield", "United States", "us"),
                    settlement(2, "Springfield", "United States", "us")
                ]),
                "Philly" => json!([settlement(3, "Philadelphia", "United States", "us")]),
                "London" => json!([settlement(4, "London", "United Kingdom", "gb")]),
                other => panic!("asked for {other}"),
            };
            axum::Json(hits)
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let service = pinakes_core::event::service::EventService {
        pool: pool.clone(),
        // Even with a lenient score, a contradicting country never places a posting.
        config: EventConfig {
            geocode_score: 0.5,
            ..Default::default()
        },
        osm: Arc::new(
            OsmResolver::new(
                pool.clone(),
                OsmConfig {
                    nominatim_url: format!("http://{addr}").into(),
                    requests_per_second: 1000.0,
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
    };
    for (town, country) in [
        ("Springfield", "United States"),
        ("Philly", "United States"),
        ("London", "Canada"),
    ] {
        let base: url::Url = "https://jobs.example/p".parse().unwrap();
        let mut doc = ResourceMeta::new(base.as_str(), "jsonld", 3600);
        pinakes_core::kinds::jobs::from_jsonld(
            &json!({"@type": "JobPosting", "title": "Role",
                "jobLocation": {"address": {"addressLocality": town, "addressCountry": country}}}),
            &base,
        )
        .apply(&mut doc);
        assert!(doc.event.venue.is_some(), "{town}");
        service.workplace(&mut doc).await.unwrap();
        let venue = doc.event.venue.as_ref().unwrap();
        assert_eq!(venue.osm_id, None, "{town}, {country} is not placed");
        assert!(doc.location.is_none(), "{town}");
    }
    let saved: i64 = sqlx::query_scalar("SELECT count(*) FROM osm_place")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(saved, 0, "nothing geocoded is saved");
    server.abort();
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_workplace_is_never_in_another_region_or_postal_region(pool: PgPool) {
    // Nominatim's sole Springfield is Springfield, Missouri: a posting in Springfield, Illinois
    // (by name or code, in its address or in its one-line place) or with a postcode of another
    // postal region is not placed there, even at a lenient score; one in Missouri is.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/search",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            assert_eq!(q["featureType"], "settlement");
            assert!(
                q.get("city").is_some_and(|c| c == "Springfield")
                    || q.get("q").is_some_and(|q| q.starts_with("Springfield,")),
                "{q:?}"
            );
            let mut hit = settlement(5, "Springfield", "United States", "us");
            hit["address"]["state"] = "Missouri".into();
            hit["address"]["ISO3166-2-lvl4"] = "US-MO".into();
            hit["address"]["postcode"] = "65801".into();
            axum::Json(json!([hit]))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let service = pinakes_core::event::service::EventService {
        pool: pool.clone(),
        config: EventConfig {
            geocode_score: 0.5,
            ..Default::default()
        },
        osm: Arc::new(
            OsmResolver::new(
                pool.clone(),
                OsmConfig {
                    nominatim_url: format!("http://{addr}").into(),
                    requests_per_second: 1000.0,
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
    };
    let placed = |address: Value| {
        let service = &service;
        async move {
            let base: url::Url = "https://jobs.example/p".parse().unwrap();
            let mut doc = ResourceMeta::new(base.as_str(), "jsonld", 3600);
            pinakes_core::kinds::jobs::from_jsonld(
                &json!({"@type": "JobPosting", "title": "Role",
                    "jobLocation": {"address": address}}),
                &base,
            )
            .apply(&mut doc);
            service.workplace(&mut doc).await.unwrap();
            doc.event.venue.unwrap().osm_id
        }
    };
    for address in [
        json!({"addressLocality": "Springfield", "addressRegion": "Illinois", "addressCountry": "US"}),
        json!({"addressLocality": "Springfield", "addressRegion": "IL", "addressCountry": "US"}),
        json!({"addressLocality": "Springfield", "postalCode": "90210", "addressCountry": "US"}),
        json!({"addressLocality": "Springfield, IL"}),
        json!({"addressLocality": "Springfield, IL, US"}),
        json!({"addressLocality": "Springfield, 90210"}),
        json!({"addressLocality": "Springfield, MO 90210"}),
    ] {
        assert_eq!(placed(address.clone()).await, None, "{address}");
    }
    let saved: i64 = sqlx::query_scalar("SELECT count(*) FROM osm_place")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(saved, 0, "nothing geocoded is saved");
    for address in [
        json!({"addressLocality": "Springfield", "addressRegion": "Missouri", "addressCountry": "US"}),
        json!({"addressLocality": "Springfield", "addressRegion": "MO", "postalCode": "65806", "addressCountry": "US"}),
        json!({"addressLocality": "Springfield", "addressCountry": "US"}),
        json!({"addressLocality": "Springfield, MO"}),
        json!({"addressLocality": "Springfield, MO 65806, US"}),
        // Not written like the settlement's code, or its country: not compared.
        json!({"addressLocality": "Springfield, Missouri"}),
        json!({"addressLocality": "Springfield, USA"}),
        json!({"addressLocality": "Springfield, US"}),
    ] {
        assert_eq!(
            placed(address.clone()).await.as_deref(),
            Some("relation/5"),
            "{address}"
        );
    }
    server.abort();
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_one_line_place_is_compared_by_its_region_code_and_postcode(pool: PgPool) {
    // Each town has one settlement. A state's or province's code after the town contradicts
    // one in another country or with another code, unless it is the settlement's own code
    // (Tamil Nadu's TN, which the table gives Tennessee); a qualifier ("EU", "HQ") or a
    // district's number is no region or postcode.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/search",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            let town = q["q"].split(',').next().unwrap().to_owned();
            let (id, country, code, region, postcode) = match town.as_str() {
                "London" => (11, "United Kingdom", "gb", "GB-ENG", "SW1A 1AA"),
                "Berlin" => (12, "Germany", "de", "DE-BE", "10117"),
                "New York" => (13, "United States", "us", "US-NY", "10001"),
                "Ho Chi Minh City" => (14, "Vietnam", "vn", "VN-SG", "70000"),
                "Toronto" => (15, "Canada", "ca", "CA-ON", "M5H 2N2"),
                "Perth" => (16, "Australia", "au", "AU-WA", "6000"),
                "Chennai" => (17, "India", "in", "IN-TN", "600001"),
                other => panic!("asked for {other}"),
            };
            let mut hit = settlement(id, &town, country, code);
            hit["address"]["ISO3166-2-lvl4"] = region.into();
            hit["address"]["postcode"] = postcode.into();
            axum::Json(json!([hit]))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let service = pinakes_core::event::service::EventService {
        pool: pool.clone(),
        config: EventConfig {
            geocode_score: 0.5,
            ..Default::default()
        },
        osm: Arc::new(
            OsmResolver::new(
                pool.clone(),
                OsmConfig {
                    nominatim_url: format!("http://{addr}").into(),
                    requests_per_second: 1000.0,
                    ..Default::default()
                },
            )
            .unwrap(),
        ),
    };
    let placed = |line: &str| {
        let service = &service;
        let line = line.to_owned();
        async move {
            let base: url::Url = "https://jobs.example/p".parse().unwrap();
            let mut doc = ResourceMeta::new(base.as_str(), "jsonld", 3600);
            pinakes_core::kinds::jobs::from_jsonld(
                &json!({"@type": "JobPosting", "title": "Role",
                    "jobLocation": {"address": {"addressLocality": line}}}),
                &base,
            )
            .apply(&mut doc);
            service.workplace(&mut doc).await.unwrap();
            doc.event.venue.unwrap().osm_id
        }
    };
    for line in [
        "London, ON N6A 3K7",
        "London, ON",
        "Toronto, NY",
        "Perth, TX",
        "New York, NY 90210",
        "Berlin, 20095",
        "Perth, WA 2000",
        "Chennai, TX",
    ] {
        assert_eq!(placed(line).await, None, "{line}");
    }
    for (line, id) in [
        ("Berlin, EU", 12),
        ("New York, HQ", 13),
        ("Ho Chi Minh City, District 1", 14),
        ("Ho Chi Minh City, 2nd floor", 14),
        ("Berlin, DE", 12),
        ("Toronto, CA", 15),
        ("Toronto, ON M5H 2N2", 15),
        ("Perth, WA", 16),
        ("New York, NY 10001, US", 13),
        ("London, UK", 11),
        ("London, England", 11),
        ("Chennai, TN", 17),
        ("Chennai, TN 600001", 17),
    ] {
        assert_eq!(placed(line).await, Some(format!("relation/{id}")), "{line}");
    }
    server.abort();
}

async fn run_greenhouse_queue(
    pool: &PgPool,
    redirect_to_credential: bool,
    event_enabled: bool,
    geocoding: bool,
) -> (String, usize, Value) {
    use pinakes_core::{queue, telemetry::Metrics};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let nominatim_calls = Arc::new(AtomicUsize::new(0));
    let calls = nominatim_calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let nominatim = Router::new().route(
        "/search",
        get(move |Query(q): Query<HashMap<String, String>>| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(q["featureType"], "settlement");
                assert_eq!(q.get("q").map(String::as_str), Some("Berlin, Germany"));
                axum::Json(json!([settlement(12, "Berlin", "Germany", "de")]))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, nominatim).await.unwrap() });

    struct BoardApi {
        redirect_to_credential: bool,
        body: Vec<u8>,
    }
    #[async_trait::async_trait]
    impl Transport for BoardApi {
        async fn get(&self, url: &url::Url, a: &[SocketAddr]) -> anyhow::Result<Fetched> {
            self.get_with(url, a, &FetchOptions::default()).await
        }
        async fn get_with(
            &self,
            url: &url::Url,
            _: &[SocketAddr],
            _: &FetchOptions,
        ) -> anyhow::Result<Fetched> {
            assert_eq!(url.host_str(), Some("boards-api.greenhouse.io"));
            assert_eq!(url.path(), "/v1/boards/figma/jobs/5783812004");
            if self.redirect_to_credential && url.query() == Some("pay_transparency=true") {
                return Ok(Fetched {
                    location: Some(
                        "https://boards-api.greenhouse.io/v1/boards/figma/jobs/5783812004?token=test-secret"
                            .into(),
                    ),
                    ..common::fetched(url.clone(), 302, "text/plain".into(), vec![])
                });
            }
            Ok(common::fetched(
                url.clone(),
                200,
                "application/json".into(),
                self.body.clone(),
            ))
        }
    }

    let body = std::fs::read(format!(
        "{}/tests/fixtures/sources/greenhouse/greenhouse-figma-5783812004.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let uri = "https://job-boards.greenhouse.io/figma/jobs/5783812004";
    let id = store::ensure_resource(pool, uri).await.unwrap();
    sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 second' WHERE id=$1")
        .bind(&id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag','jobs',$3,now())")
        .bind(&id)
        .bind("a".repeat(52))
        .bind(format!("/pub/app/tags/{id}"))
        .execute(pool)
        .await
        .unwrap();

    let mut config = Config::default();
    config.pubky.enabled = false;
    config.canary.enabled = false;
    config.event.enabled = event_enabled;
    config.event.geocoding = geocoding;
    config.osm.nominatim_url = format!("http://{addr}").into();
    config.osm.requests_per_second = 1000.0;
    config.egress.host_requests_per_second = 1000.0;
    let egress = Egress::with_backends(
        config.egress.clone(),
        Arc::new(PublicDns),
        Arc::new(BoardApi {
            redirect_to_credential,
            body,
        }),
    );
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let wake = Arc::new(tokio::sync::Notify::new());
    let mut workers = queue::spawn_with_egress(
        pool.clone(),
        config.clone(),
        wake.clone(),
        shutdown,
        Arc::new(Metrics::new().unwrap()),
        egress,
    )
    .unwrap();
    wake.notify_waiters();
    let started = std::time::Instant::now();
    loop {
        let status: String = sqlx::query_scalar("SELECT status FROM resource WHERE id=$1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
        if status != "pending" || started.elapsed() > std::time::Duration::from_secs(30) {
            assert_eq!(status, "ok", "queue failed to resolve posting");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    stop.send(true).unwrap();
    while workers.join_next().await.is_some() {}
    server.abort();

    let app = api::router(AppState::new(pool.clone(), config).unwrap());
    let (code, card) = call(&app, &format!("/v1/resources/{id}")).await;
    assert_eq!(code, 200, "{card}");
    (id, nominatim_calls.load(Ordering::SeqCst), card)
}

#[sqlx::test(migrations = "../../migrations")]
async fn greenhouse_posting_is_placed_through_the_queue(pool: PgPool) {
    if !pinakes_core::test_support::needs_sources(&["greenhouse"]) {
        return;
    }
    let (id, calls, card) = run_greenhouse_queue(&pool, false, true, true).await;
    assert_eq!(calls, 1, "mock Nominatim should be asked once");
    assert_eq!(card["type"], "JobPosting");
    assert_eq!(card["point"]["lat"], 51.5);
    assert_eq!(card["point"]["lon"], -0.12);
    assert!(card["attribution"]
        .as_str()
        .is_some_and(|a| a.contains("OpenStreetMap")));
    assert_eq!(card["venue"]["name"], "Berlin, Germany");
    let stored: Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(stored.get("no_geocode").is_none());

    let app = api::router(AppState::new(pool, Config::default()).unwrap());
    let (code, search) = call(
        &app,
        "/v1/search?type=JobPosting&near=51.5,-0.12&radius=20000",
    )
    .await;
    assert_eq!(code, 200, "{search}");
    assert_eq!(ids(&search), [id]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn greenhouse_redirect_to_credential_is_not_geocoded(pool: PgPool) {
    if !pinakes_core::test_support::needs_sources(&["greenhouse"]) {
        return;
    }
    let (id, calls, card) = run_greenhouse_queue(&pool, true, true, true).await;
    assert_eq!(
        calls, 0,
        "redirected credential URL must never be sent to Nominatim"
    );
    assert_eq!(card["type"], "JobPosting");
    assert_eq!(card["point"], Value::Null);
    assert_eq!(card["attribution"], Value::Null);
    assert_eq!(card["venue"]["name"], "Berlin, Germany");
    let stored: Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(stored.get("no_geocode").is_none());
    assert!(stored.get("warnings").is_none());
}

#[sqlx::test(migrations = "../../migrations")]
async fn greenhouse_posting_respects_geocoding_and_events_switches(pool: PgPool) {
    if !pinakes_core::test_support::needs_sources(&["greenhouse"]) {
        return;
    }
    let (id, calls, card) = run_greenhouse_queue(&pool, false, true, false).await;
    assert_eq!(calls, 0, "geocoding=false must not call Nominatim");
    assert_eq!(card["type"], "JobPosting");
    assert_eq!(card["point"], Value::Null);
    assert_eq!(card["attribution"], Value::Null);
    assert_eq!(card["venue"]["name"], "Berlin, Germany");
    let stored: Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(stored.get("warnings").is_none());
}

#[sqlx::test(migrations = "../../migrations")]
async fn greenhouse_posting_is_not_geocoded_when_events_disabled(pool: PgPool) {
    if !pinakes_core::test_support::needs_sources(&["greenhouse"]) {
        return;
    }
    let (id, calls, card) = run_greenhouse_queue(&pool, false, false, true).await;
    assert_eq!(calls, 0, "event.enabled=false must not call Nominatim");
    assert_eq!(card["type"], "JobPosting");
    assert_eq!(card["point"], Value::Null);
    assert_eq!(card["attribution"], Value::Null);
    assert_eq!(card["venue"]["name"], "Berlin, Germany");
    let stored: Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(stored.get("warnings").is_none());
}

#[sqlx::test(migrations = "../../migrations")]
async fn official_fallback_does_not_parse_events_or_geocode(pool: PgPool) {
    if !pinakes_core::test_support::needs_sources(&["discourse"]) {
        return;
    }
    Box::pin(run_official_fallback(pool)).await;
}

async fn run_official_fallback(pool: PgPool) {
    use pinakes_core::{queue, telemetry::Metrics};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let nominatim_calls = Arc::new(AtomicUsize::new(0));
    let calls = nominatim_calls.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let nominatim = Router::new().route(
        "/search",
        get(move || {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!([settlement(12, "Berlin", "Germany", "de")]))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, nominatim).await.unwrap() });

    struct DeclinedEventPage;
    #[async_trait::async_trait]
    impl Transport for DeclinedEventPage {
        async fn get(&self, url: &url::Url, a: &[SocketAddr]) -> anyhow::Result<Fetched> {
            self.get_with(url, a, &FetchOptions::default()).await
        }
        async fn get_with(
            &self,
            url: &url::Url,
            _: &[SocketAddr],
            _: &FetchOptions,
        ) -> anyhow::Result<Fetched> {
            assert_eq!(url.host_str(), Some("fallback-event.example.org"));
            if url.path() == "/t/123.json" {
                return Ok(common::fetched(
                    url.clone(),
                    404,
                    "text/html".into(),
                    b"not a forum".to_vec(),
                ));
            }
            assert_eq!(url.path(), "/t/open-day/123");
            let html = r#"<!doctype html><html><head><title>Open Day</title>
<script type="application/ld+json">{
  "@context": "https://schema.org",
  "@type": "Event",
  "name": "Open Day",
  "startDate": "2027-06-01T10:00:00Z",
  "location": {
    "@type": "Place",
    "name": "Berlin Hall",
    "address": {
      "@type": "PostalAddress",
      "streetAddress": "1 Main St",
      "addressLocality": "Berlin",
      "addressCountry": "DE"
    }
  }
}</script></head><body>Open Day</body></html>"#;
            Ok(common::fetched(
                url.clone(),
                200,
                "text/html".into(),
                html.as_bytes().to_vec(),
            ))
        }
    }

    let uri = "https://fallback-event.example.org/t/open-day/123";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 second' WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag','events',$3,now())")
        .bind(&id)
        .bind("a".repeat(52))
        .bind(format!("/pub/app/tags/{id}"))
        .execute(&pool)
        .await
        .unwrap();

    let mut config = Config::default();
    config.pubky.enabled = false;
    config.canary.enabled = false;
    config.event.enabled = true;
    config.event.geocoding = true;
    config.osm.nominatim_url = format!("http://{addr}").into();
    config.osm.requests_per_second = 1000.0;
    config.egress.host_requests_per_second = 1000.0;
    let egress = Egress::with_backends(
        config.egress.clone(),
        Arc::new(PublicDns),
        Arc::new(DeclinedEventPage),
    );
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let wake = Arc::new(tokio::sync::Notify::new());
    let mut workers = queue::spawn_with_egress(
        pool.clone(),
        config.clone(),
        wake.clone(),
        shutdown,
        Arc::new(Metrics::new().unwrap()),
        egress,
    )
    .unwrap();
    wake.notify_waiters();
    let started = std::time::Instant::now();
    loop {
        let status: String = sqlx::query_scalar("SELECT status FROM resource WHERE id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        if status != "pending" || started.elapsed() > std::time::Duration::from_secs(30) {
            assert_eq!(status, "ok", "queue failed to resolve fallback link");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    stop.send(true).unwrap();
    while workers.join_next().await.is_some() {}
    server.abort();

    let app = api::router(AppState::new(pool, config).unwrap());
    let (code, card) = call(&app, &format!("/v1/resources/{id}")).await;
    assert_eq!(code, 200, "{card}");
    assert_eq!(
        nominatim_calls.load(Ordering::SeqCst),
        0,
        "official web fallback must not reach Nominatim"
    );
    assert_eq!(card["type"], "WebPage");
    assert_eq!(card["start"], Value::Null);
    assert_eq!(card["point"], Value::Null);
}

/// A slow Nominatim lookup times out inside `place_workplace` and still returns the posting card.
/// The `workplace_deadline` cap against the route's budget is unit-tested in `resolver::cards`.
#[tokio::test(start_paused = true)]
async fn slow_workplace_lookup_leaves_the_posting_card() {
    if !pinakes_core::test_support::needs_sources(&["greenhouse"]) {
        return;
    }
    use pinakes_core::{event::service::EventService, resolver::cards::CardResolver};
    use std::time::Duration;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let nominatim = Router::new().route(
        "/search",
        get(|| async {
            std::future::pending::<()>().await;
            axum::Json(json!([]))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, nominatim).await.unwrap() });

    struct SlowBoard(Vec<u8>);
    #[async_trait::async_trait]
    impl Transport for SlowBoard {
        async fn get(&self, url: &url::Url, a: &[SocketAddr]) -> anyhow::Result<Fetched> {
            self.get_with(url, a, &FetchOptions::default()).await
        }
        async fn get_with(
            &self,
            url: &url::Url,
            _: &[SocketAddr],
            _: &FetchOptions,
        ) -> anyhow::Result<Fetched> {
            tokio::time::sleep(Duration::from_secs(9)).await;
            Ok(common::fetched(
                url.clone(),
                200,
                "application/json".into(),
                self.0.clone(),
            ))
        }
    }

    let body = std::fs::read(format!(
        "{}/tests/fixtures/sources/greenhouse/greenhouse-figma-5783812004.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let mut config = Config::default();
    config.event.enabled = true;
    config.event.geocoding = true;
    config.osm.nominatim_url = format!("http://{addr}").into();
    config.osm.requests_per_second = 1000.0;
    config.egress.host_requests_per_second = 1000.0;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy("postgresql://postgres@127.0.0.1/unused")
        .unwrap();
    let osm = Arc::new(OsmResolver::new(pool.clone(), config.osm.clone()).unwrap());
    let events = Arc::new(EventService {
        pool,
        config: config.event.clone(),
        osm,
    });
    let mut resolver = CardResolver::new(
        "official",
        Arc::new(config.clone()),
        Egress::with_backends(
            config.egress.clone(),
            Arc::new(PublicDns),
            Arc::new(SlowBoard(body)),
        ),
    );
    resolver.workplaces = Some(events);

    let doc = resolver
        .resolve("https://job-boards.greenhouse.io/figma/jobs/5783812004")
        .await
        .expect("slow Nominatim must not drop the card");
    server.abort();
    assert_eq!(doc.type_name, "JobPosting");
    assert_eq!(doc.event.warnings, vec!["venue_unavailable"]);
}
