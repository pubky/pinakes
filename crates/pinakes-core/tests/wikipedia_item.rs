//! A Wikipedia article's card takes its type, point and facts from the Wikidata item its summary
//! names, through the web resolver, against recorded answers (`tests/fixtures/hubs`, see its
//! provenance.json): one item read and one labels read per card, and a Wikidata that fails or
//! does not answer in time leaves the summary's `Article`, marked to keep what the stored card
//! took from its item, and an early read again.
use pinakes_core::{
    config::ResolverConfig,
    model::ResourceMeta,
    resolver::{
        egress::{Egress, FetchOptions, Fetched, Transport},
        web::WebResolver,
        Resolver,
    },
};
use serde_json::Value;
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

mod common;
use common::PublicDns;

const RACE: &str = "https://en.wikipedia.org/wiki/24_Hours_of_Daytona";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/hubs/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

/// How Wikidata answers.
#[derive(Clone, Copy, Default, PartialEq)]
enum Wikidata {
    /// As recorded.
    #[default]
    Recorded,
    /// The item read answers 503.
    ItemBusy,
    /// The labels read answers 503.
    LabelsBusy,
    /// Never answers.
    Silent,
}
#[derive(Clone, Copy, Default)]
struct Mode {
    wikidata: Wikidata,
    /// The summary names no Wikidata item.
    no_item: bool,
    /// The summary's answer is past its size cap (the article's page answers).
    summary_too_large: bool,
    /// The summary answers 503 (the article's page answers).
    summary_busy: bool,
    /// The summary's connection closes mid-answer (the article's page answers).
    summary_broken: bool,
}
/// Answers by host, path and query from the recorded fixtures; records each request.
struct Recorded {
    mode: Mode,
    seen: Mutex<Vec<String>>,
}
impl Recorded {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Self {
            mode,
            seen: Mutex::default(),
        })
    }
    /// The requests to `host` whose query has `props=<props>` (any, for an empty `props`).
    fn to(&self, host: &str, props: &str) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with(&format!("{host}/")) && s.contains(props))
            .count()
    }
}
#[async_trait::async_trait]
impl Transport for Recorded {
    async fn get(&self, url: &url::Url, addresses: &[SocketAddr]) -> anyhow::Result<Fetched> {
        self.get_with(url, addresses, &FetchOptions::default())
            .await
    }
    async fn get_with(
        &self,
        url: &url::Url,
        _: &[SocketAddr],
        _: &FetchOptions,
    ) -> anyhow::Result<Fetched> {
        let host = url.host_str().unwrap_or_default().to_owned();
        let query = |k: &str| {
            url.query_pairs()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        self.seen.lock().unwrap().push(format!(
            "{host}{}?{}",
            url.path(),
            url.query().unwrap_or_default()
        ));
        let json = "application/json";
        if host == "en.wikipedia.org"
            && (self.mode.summary_too_large || self.mode.summary_busy || self.mode.summary_broken)
        {
            if url.path().starts_with("/api/rest_v1/page/summary/") {
                anyhow::ensure!(
                    !self.mode.summary_broken,
                    "connection closed before message completed"
                );
                if self.mode.summary_busy {
                    return Ok(common::fetched(
                        url.clone(),
                        503,
                        json.into(),
                        b"{}".to_vec(),
                    ));
                }
                return Err(pinakes_core::resolver::egress::BodyTooLarge { cap: 1 << 20 }.into());
            }
            return Ok(common::fetched(
                url.clone(),
                200,
                "text/html".into(),
                b"<title>24 Hours of Daytona - Wikipedia</title>".to_vec(),
            ));
        }
        let (status, body) = match (host.as_str(), url.path()) {
            ("en.wikipedia.org", "/api/rest_v1/page/summary/24%5FHours%5Fof%5FDaytona") => {
                let mut v: Value =
                    serde_json::from_slice(&fixture("enwiki-summary-24-hours-of-daytona.json"))
                        .unwrap();
                if self.mode.no_item {
                    v.as_object_mut().unwrap().remove("wikibase_item");
                }
                (200, serde_json::to_vec(&v).unwrap())
            }
            ("www.wikidata.org", "/w/api.php") => {
                if self.mode.wikidata == Wikidata::Silent {
                    std::future::pending::<()>().await;
                }
                match (query("props").as_str(), query("ids").as_str()) {
                    ("claims|sitelinks/urls", "Q216330") => {
                        if self.mode.wikidata == Wikidata::ItemBusy {
                            (503, b"{}".to_vec())
                        } else {
                            (200, fixture("wd-daytona.json"))
                        }
                    }
                    ("labels", "Q1179250|Q22940089|Q30|Q371804") => {
                        assert_eq!(query("languages"), "en|mul");
                        if self.mode.wikidata == Wikidata::LabelsBusy {
                            (503, b"{}".to_vec())
                        } else {
                            (200, fixture("wd-labels-daytona.json"))
                        }
                    }
                    other => panic!("unexpected Wikidata request {other:?}"),
                }
            }
            _ => (404, b"not found".to_vec()),
        };
        Ok(Fetched {
            retry_after_secs: 60,
            ..common::fetched(url.clone(), status, json.into(), body)
        })
    }
}

/// The race's card through the web resolver, and the transport that served it.
async fn card(mode: Mode, timeout_ms: u64) -> (ResourceMeta, Arc<Recorded>) {
    let (doc, t) = read(mode, timeout_ms).await;
    (doc.unwrap(), t)
}
/// The race's read through the web resolver, and the transport that served it.
async fn read(mode: Mode, timeout_ms: u64) -> (anyhow::Result<ResourceMeta>, Arc<Recorded>) {
    read_with(mode, timeout_ms, false).await
}
/// [`read`], as the queue reads an article with a stored card when `stored`.
async fn read_with(
    mode: Mode,
    timeout_ms: u64,
    stored: bool,
) -> (anyhow::Result<ResourceMeta>, Arc<Recorded>) {
    let t = Recorded::new(mode);
    let web = WebResolver {
        oembed_policy: Default::default(),
        cards: None,
        egress: Egress::with_backends(
            common::unpaced_egress_config(),
            Arc::new(PublicDns),
            t.clone(),
        ),
        config: ResolverConfig {
            music_enrichment_timeout_ms: timeout_ms,
            ..Default::default()
        },
        events: None,
    };
    let read = web.resolve(RACE);
    let read = if stored {
        pinakes_core::sources::with_stored(pinakes_core::sources::Stored::card(RACE), read).await
    } else {
        read.await
    };
    (read, t)
}
fn attribute<'a>(doc: &'a ResourceMeta, name: &str) -> Option<&'a str> {
    doc.attributes.get(name).map(String::as_str)
}

/// A recurring race's article is an `EventSeries` with when it was first held, its country,
/// track and sports, from one item read and one labels read; its title and text stay the
/// summary's, and it is read again on its own schedule.
#[tokio::test]
async fn an_article_card_takes_its_items_type_and_facts() {
    let (doc, t) = card(Mode::default(), 8000).await;
    assert_eq!(doc.type_name, "EventSeries");
    assert!(doc.type_path.iter().any(|p| p == "Event"));
    assert_eq!(doc.name.as_deref(), Some("24 Hours of Daytona"));
    assert_eq!(doc.site, "Wikipedia (en)");
    assert_eq!(attribute(&doc, "started"), Some("1962"));
    assert_eq!(attribute(&doc, "country"), Some("United States"));
    assert_eq!(
        attribute(&doc, "location"),
        Some("Daytona International Speedway")
    );
    assert_eq!(
        attribute(&doc, "sport"),
        Some("sports car racing; automobile endurance racing")
    );
    // A series has no date of its own.
    assert!(doc.start.is_none() && doc.end.is_none());
    assert!(doc.refresh_by.is_none() && !doc.unread_item);
    assert_eq!(t.to("www.wikidata.org", "props=claims"), 1);
    assert_eq!(t.to("www.wikidata.org", "props=labels"), 1);
}

/// A busy Wikidata leaves the summary's `Article` without facts and reads the card again
/// early; busy labels leave the type and the dates, not the facts that name items. A summary
/// that names no item asks Wikidata nothing.
#[tokio::test]
async fn a_failed_item_read_leaves_the_summarys_card() {
    let (doc, t) = card(
        Mode {
            wikidata: Wikidata::ItemBusy,
            ..Default::default()
        },
        8000,
    )
    .await;
    assert_eq!(doc.type_name, "Article");
    assert_eq!(doc.name.as_deref(), Some("24 Hours of Daytona"));
    assert_eq!(attribute(&doc, "started"), None);
    // The stored card keeps what it took from the item (`ResourceMeta::keep_enriched`).
    assert!(doc.unread_item);
    let early = doc.refresh_by.expect("an early read again");
    assert!(early <= chrono::Utc::now() + chrono::Duration::seconds(3600));
    assert_eq!(t.to("www.wikidata.org", "props=labels"), 0);

    let (doc, t) = card(
        Mode {
            wikidata: Wikidata::LabelsBusy,
            ..Default::default()
        },
        8000,
    )
    .await;
    assert_eq!(doc.type_name, "EventSeries");
    assert_eq!(attribute(&doc, "started"), Some("1962"));
    assert_eq!(attribute(&doc, "country"), None);
    assert!(doc.refresh_by.is_some() && doc.unread_item);
    assert_eq!(t.to("www.wikidata.org", "props=labels"), 1);

    let (doc, t) = card(
        Mode {
            no_item: true,
            ..Default::default()
        },
        8000,
    )
    .await;
    assert_eq!(doc.type_name, "Article");
    assert!(doc.refresh_by.is_none() && !doc.unread_item);
    assert_eq!(t.to("www.wikidata.org", ""), 0);
}

/// A Wikidata that does not answer holds the card no longer than
/// `limits.music_enrichment_timeout_ms`: the summary's card, read again early.
#[tokio::test]
async fn a_silent_wikidata_holds_the_card_no_longer_than_its_budget() {
    let started = Instant::now();
    let (doc, _) = card(
        Mode {
            wikidata: Wikidata::Silent,
            ..Default::default()
        },
        300,
    )
    .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(doc.type_name, "Article");
    assert!(doc.refresh_by.is_some() && doc.unread_item);
}

/// Where the article has a stored card, a summary read that failed (an answer past its size
/// cap, a connection closed mid-answer) or a busy summary (a 503) fails the card's read, so that
/// card stays: the article's page is not read for a plainer card instead. An article without a
/// stored card is read from its page.
#[tokio::test]
async fn a_failed_summary_read_keeps_the_stored_card() {
    for (mode, class) in [
        (
            Mode {
                summary_too_large: true,
                ..Default::default()
            },
            "too_large",
        ),
        (
            Mode {
                summary_busy: true,
                ..Default::default()
            },
            "upstream",
        ),
        (
            Mode {
                summary_broken: true,
                ..Default::default()
            },
            "parse",
        ),
    ] {
        let (read, t) = read_with(mode, 8000, true).await;
        let error = read.unwrap_err();
        assert_eq!(
            pinakes_core::resolver::error_class(&error),
            class,
            "{error:#}"
        );
        assert_eq!(t.to("en.wikipedia.org", ""), 1, "only the summary is asked");
        let (read, t) = read_with(mode, 8000, false).await;
        let doc = read.unwrap();
        assert!(
            doc.name.as_deref().is_some_and(|n| n.contains("Daytona")),
            "{class}: {:?}",
            doc.name
        );
        assert_eq!(
            t.to("en.wikipedia.org", ""),
            2,
            "the summary, then the page"
        );
    }
}
