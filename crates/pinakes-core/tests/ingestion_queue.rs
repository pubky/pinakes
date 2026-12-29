use chrono::Utc;
use pinakes_core::test_support::{has_sources, needs_sources};
use pinakes_core::{
    config::{IngestConfig, QueueConfig},
    ingest,
    model::{identity, ResourceMeta, Status},
    nexus::{Change, Changes, FeedPage, Kind, Op},
    queue,
    resolver::Resolver,
    store,
    telemetry::Metrics,
};
use sqlx::PgPool;
use std::time::Duration;
mod common;
use common::{media::PublicDns, Lines};

fn author(seed: &str) -> String {
    let mut bytes = [0; 52];
    blake3::Hasher::new()
        .update(seed.as_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    bytes
        .iter()
        .map(|b| b"ybndrfg8ejkmcpqxot1uwisza345h769"[(b & 31) as usize] as char)
        .collect()
}
fn change(uri: &str, author_seed: &str, path: &str) -> Change {
    let (_, uri, _) = identity(uri).unwrap();
    Change {
        op: Op::Put,
        uri,
        kind: Kind::Tag,
        author: author(author_seed),
        object_path: path.into(),
        label: Some("rust".into()),
        at: Utc::now().timestamp_millis(),
    }
}
async fn batch(pool: &PgPool, lines: Vec<Change>, epoch: Option<&str>) -> bool {
    let saved = ingest::cursor(pool, "fixture").await.unwrap();
    let next = saved.cursor + lines.len() as i64;
    ingest::apply(
        pool,
        "fixture",
        &saved,
        &FeedPage {
            page: Changes {
                lines,
                next_cursor: next,
                skipped: Default::default(),
            },
            epoch: epoch.map(str::to_owned),
            length: next,
        },
        &IngestConfig::default(),
        &Metrics::new().unwrap(),
    )
    .await
    .unwrap()
}
async fn refs(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM reference")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = "../../migrations")]
async fn put_delete_replay_and_grace(pool: PgPool) {
    let a = change("https://example.org/a", "author-a", "/pub/app/tags/shared");
    let mut b = a.clone();
    b.author = author("author-b");
    assert!(batch(&pool, vec![a.clone(), a.clone(), b.clone()], Some("one")).await);
    assert_eq!(refs(&pool).await, 2);
    let score: f64 = sqlx::query_scalar("SELECT score FROM resource_score")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!((score - 3.0_f64.ln()).abs() < 0.0001);
    // Another link is another tag, whatever file the line names; lines need not come in
    // timestamp order.
    let mut edit = change("https://example.org/b", "author-a", &a.object_path);
    edit.at = a.at - 100000;
    batch(&pool, vec![edit.clone()], Some("one")).await;
    assert_eq!(refs(&pool).await, 3);
    let mut del = a.clone();
    del.op = Op::Del;
    let mut del_edit = edit.clone();
    del_edit.op = Op::Del;
    batch(&pool, vec![del.clone(), del, del_edit], None).await;
    assert_eq!(refs(&pool).await, 1);
    let left: String = sqlx::query_scalar("SELECT author FROM reference")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, b.author);
    assert_eq!(
        ingest::cursor(&pool, "fixture")
            .await
            .unwrap()
            .epoch
            .as_deref(),
        Some("one")
    );
    assert_eq!(store::cleanup(&pool, 7, 7 * 24).await.unwrap(), 0);
    sqlx::query("UPDATE resource SET orphaned_at=now()-interval '8 days' WHERE id=$1")
        .bind(identity(&edit.uri).unwrap().0)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(store::cleanup(&pool, 7, 7 * 24).await.unwrap(), 1);
    assert_eq!(refs(&pool).await, 1);
}
/// The tags' rows, as (author seed, label, link), in order.
async fn tags(pool: &PgPool, seeds: &[&str]) -> Vec<(String, String, String)> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT f.author,f.label,r.uri FROM reference f JOIN resource r ON r.id=f.resource_id \
         WHERE f.kind='tag' ORDER BY 1,2,3",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut named: Vec<_> = rows
        .into_iter()
        .map(|(a, label, uri)| {
            let seed = seeds.iter().find(|s| author(s) == a).expect("known author");
            (seed.to_string(), label, uri)
        })
        .collect();
    named.sort();
    named
}
fn tag(op: Op, seed: &str, uri: &str, label: &str, path: &str) -> Change {
    let mut line = change(uri, seed, path);
    line.op = op;
    line.label = Some(label.into());
    line
}
const LINK: &str = "https://example.org/tagged";
fn link() -> String {
    identity(LINK).unwrap().1
}
const V0: &str = "/pub/pubky.app/tags/0034TAGV0ID";
const V1: &str = "/pub/social/v1/tags/0034TAGV1ID";

/// A tag is its author's label on a link: a second file landing on the same tag (two spellings
/// of one link, or a user's `pubky.app` and `social/v1` copies) is the same reference, and its
/// row names no file.
#[sqlx::test(migrations = "../../migrations")]
async fn a_tag_put_from_another_file_is_the_same_reference(pool: PgPool) {
    batch(&pool, vec![tag(Op::Put, "a", LINK, "rust", V0)], None).await;
    batch(&pool, vec![tag(Op::Put, "a", LINK, "rust", V1)], None).await;
    assert_eq!(refs(&pool).await, 1);
    let (path, key): (String, String) =
        sqlx::query_as("SELECT object_path,unit_key FROM reference")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(path, ingest::TAG_PATH);
    assert!(key.starts_with("tag:") && key.len() == 36, "{key}");
}
/// A user's `pubky.app` tags are rewritten to `social/v1` without feed lines: the del names the
/// new file, the put named the old one, and the tag goes.
#[sqlx::test(migrations = "../../migrations")]
async fn a_tag_del_naming_the_rewritten_file_deletes_the_tag(pool: PgPool) {
    batch(&pool, vec![tag(Op::Put, "a", LINK, "rust", V0)], None).await;
    assert_eq!(refs(&pool).await, 1);
    batch(&pool, vec![tag(Op::Del, "a", LINK, "rust", V1)], None).await;
    assert_eq!(refs(&pool).await, 0);
    let orphaned: bool =
        sqlx::query_scalar("SELECT orphaned_at IS NOT NULL FROM resource WHERE id=$1")
            .bind(identity(LINK).unwrap().0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(orphaned);
}
/// Two people's tags of one link with one label are two references, even under the same file
/// name (a tag file's name is its tag's ID, the same in every user's storage): one's del leaves
/// the other's.
#[sqlx::test(migrations = "../../migrations")]
async fn two_authors_tags_of_one_link_and_label_are_two_references(pool: PgPool) {
    let seeds = ["alice", "bob"];
    batch(
        &pool,
        vec![
            tag(Op::Put, "alice", LINK, "rust", V0),
            tag(Op::Put, "bob", LINK, "rust", V0),
        ],
        None,
    )
    .await;
    assert_eq!(tags(&pool, &seeds).await.len(), 2);
    batch(&pool, vec![tag(Op::Del, "alice", LINK, "rust", V1)], None).await;
    assert_eq!(
        tags(&pool, &seeds).await,
        [("bob".to_string(), "rust".to_string(), link())]
    );
}
/// One author's two labels on one link are two references: deleting one leaves the other.
#[sqlx::test(migrations = "../../migrations")]
async fn one_author_s_two_labels_on_one_link_are_two_references(pool: PgPool) {
    let seeds = ["a"];
    batch(
        &pool,
        vec![
            tag(Op::Put, "a", LINK, "rust", V0),
            tag(Op::Put, "a", LINK, "music", V0),
        ],
        None,
    )
    .await;
    assert_eq!(tags(&pool, &seeds).await.len(), 2);
    batch(&pool, vec![tag(Op::Del, "a", LINK, "music", V1)], None).await;
    assert_eq!(
        tags(&pool, &seeds).await,
        [("a".to_string(), "rust".to_string(), link())]
    );
}
/// The feed delivers at least once, and a del can come before Nexus's graph delete (and come
/// again on its retry): repeated puts, from either of a tag's files, and repeated dels change
/// nothing more than one does.
#[sqlx::test(migrations = "../../migrations")]
async fn repeated_tag_puts_and_dels_are_harmless(pool: PgPool) {
    let seeds = ["a", "b"];
    let put = tag(Op::Put, "a", LINK, "rust", V0);
    let mut again = put.clone();
    again.at += 1;
    let moved = tag(Op::Put, "a", LINK, "rust", V1);
    let other = tag(Op::Put, "b", LINK, "rust", V0);
    batch(&pool, vec![put.clone(), again, moved, other, put], None).await;
    assert_eq!(tags(&pool, &seeds).await.len(), 2);
    let del = tag(Op::Del, "a", LINK, "rust", V1);
    batch(&pool, vec![del.clone(), del.clone()], None).await;
    batch(&pool, vec![del], None).await;
    assert_eq!(
        tags(&pool, &seeds).await,
        [("b".to_string(), "rust".to_string(), link())]
    );
    // A put after the dels is the tag again.
    batch(&pool, vec![tag(Op::Put, "a", LINK, "rust", V1)], None).await;
    assert_eq!(tags(&pool, &seeds).await.len(), 2);
}
#[sqlx::test(migrations = "../../migrations")]
async fn epoch_headers_length_reset_and_a_refused_page_writes_nothing(pool: PgPool) {
    let limits = IngestConfig::default();
    let metrics = Metrics::new().unwrap();
    let a = change("https://example.org/a", "author-a", "/pub/app/tags/a");
    batch(&pool, vec![a.clone()], None).await;
    // First appearance of an epoch is not a reset.
    assert!(batch(&pool, vec![a.clone()], Some("first")).await);
    assert_eq!(refs(&pool).await, 1);
    assert!(!batch(&pool, vec![a.clone()], Some("second")).await);
    assert_eq!(refs(&pool).await, 0);
    assert_eq!(ingest::cursor(&pool, "fixture").await.unwrap().cursor, 0);
    batch(&pool, vec![a.clone()], Some("second")).await;
    let saved = ingest::cursor(&pool, "fixture").await.unwrap();
    let empty = FeedPage {
        page: Changes {
            lines: vec![],
            next_cursor: saved.cursor,
            skipped: Default::default(),
        },
        epoch: None,
        length: 0,
    };
    assert!(
        !ingest::apply(&pool, "fixture", &saved, &empty, &limits, &metrics)
            .await
            .unwrap()
    );
    assert_eq!(refs(&pool).await, 0);
    assert_eq!(
        ingest::cursor(&pool, "fixture")
            .await
            .unwrap()
            .epoch
            .as_deref(),
        Some("second")
    );
    // Nexus's own ID is not read: a line naming another one is keyed by the ID of its URI.
    let mut foreign = serde_json::to_value(&a).unwrap();
    foreign["resource_id"] = serde_json::json!("0".repeat(32));
    foreign["object_path"] = serde_json::json!("/pub/app/tags/foreign");
    foreign["label"] = serde_json::json!("foreign");
    let foreign: Change = serde_json::from_value(foreign).unwrap();
    let saved = ingest::cursor(&pool, "fixture").await.unwrap();
    // An invalid URI is rejected without stalling the batch.
    let mut bad_uri = a.clone();
    bad_uri.uri = "no scheme".into();
    let invalid = FeedPage {
        page: Changes {
            lines: vec![a.clone(), foreign, bad_uri],
            next_cursor: 3,
            skipped: Default::default(),
        },
        epoch: None,
        length: 3,
    };
    assert!(
        ingest::apply(&pool, "fixture", &saved, &invalid, &limits, &metrics)
            .await
            .unwrap()
    );
    assert_eq!(refs(&pool).await, 2);
    let keyed: Vec<String> = sqlx::query_scalar("SELECT DISTINCT resource_id FROM reference")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(keyed, [identity(&a.uri).unwrap().0]);
    assert_eq!(ingest::cursor(&pool, "fixture").await.unwrap().cursor, 3);
    assert_eq!(metrics.ingest_rejected.with_label_values(&["uri"]).get(), 1);
    // The same page again, from the cursor it was first asked with: not applied, not counted.
    assert!(
        !ingest::apply(&pool, "fixture", &saved, &invalid, &limits, &metrics)
            .await
            .unwrap()
    );
    assert_eq!(metrics.ingest_rejected.with_label_values(&["uri"]).get(), 1);
    assert_eq!(refs(&pool).await, 2);
    // A page whose next cursor does not follow from the one asked is refused whole: an error,
    // none of its lines written, the cursor where it was.
    let saved = ingest::cursor(&pool, "fixture").await.unwrap();
    let mut late = a.clone();
    late.object_path = "/pub/app/tags/late".into();
    late.label = Some("late".into());
    let skipping = FeedPage {
        page: Changes {
            lines: vec![late],
            next_cursor: saved.cursor + 2,
            skipped: Default::default(),
        },
        epoch: None,
        length: saved.cursor + 2,
    };
    let error = ingest::apply(&pool, "fixture", &saved, &skipping, &limits, &metrics)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("cursor progression"),
        "{error:#}"
    );
    assert_eq!(refs(&pool).await, 2);
    let after = ingest::cursor(&pool, "fixture").await.unwrap();
    assert_eq!((after.cursor, after.epoch), (saved.cursor, saved.epoch));
}
/// A feed reset is logged by the Nexus's host: its user info, path and query stay out of the
/// line, whatever the URL holds.
#[sqlx::test(migrations = "../../migrations")]
async fn a_feed_reset_logs_only_the_nexus_host(pool: PgPool) {
    let lines = log_lines();
    let nexus = "https://user:SECRET@reset.nexus.example.org/BASEPATH?token=CANARY";
    let limits = IngestConfig::default();
    let metrics = Metrics::new().unwrap();
    for (epoch, applied) in [("first", true), ("second", false)] {
        let saved = ingest::cursor(&pool, nexus).await.unwrap();
        let page = FeedPage {
            page: Changes {
                lines: vec![change("https://example.org/a", "a", "/pub/app/tags/a")],
                next_cursor: saved.cursor + 1,
                skipped: Default::default(),
            },
            epoch: Some(epoch.into()),
            length: saved.cursor + 1,
        };
        let done = ingest::apply(&pool, nexus, &saved, &page, &limits, &metrics);
        assert_eq!(done.await.unwrap(), applied, "{epoch}");
    }
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let line: serde_json::Value = text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|l| {
            l["fields"]["message"] == "Nexus feed reset; rebuilding references"
                && l["fields"]["nexus"] == "reset.nexus.example.org"
        })
        .unwrap_or_else(|| panic!("{text}"));
    let line = line.to_string();
    for secret in ["user", "SECRET", "BASEPATH", "CANARY", "https"] {
        assert!(!line.contains(secret), "{secret}: {line}");
    }
}
#[sqlx::test(migrations = "../../migrations")]
async fn concurrent_pollers_only_commit_a_batch_once(pool: PgPool) {
    let limits = IngestConfig::default();
    let metrics = Metrics::new().unwrap();
    let saved = ingest::cursor(&pool, "fixture").await.unwrap();
    let page = FeedPage {
        page: Changes {
            lines: vec![change("https://example.org", "a", "/pub/a")],
            next_cursor: 1,
            skipped: Default::default(),
        },
        epoch: Some("a".into()),
        length: 1,
    };
    let (a, b) = tokio::join!(
        ingest::apply(&pool, "fixture", &saved, &page, &limits, &metrics),
        ingest::apply(&pool, "fixture", &saved, &page, &limits, &metrics)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    assert_eq!(refs(&pool).await, 1);
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejects_oversized_feed_fields_without_stalling_or_truncating_keys(pool: PgPool) {
    let limits = IngestConfig {
        max_label_bytes: 6,
        max_object_path_bytes: 32,
    };
    let metrics = Metrics::new().unwrap();
    let saved = ingest::cursor(&pool, "fixture").await.unwrap();
    let mut good = change(
        "https://example.org/kept",
        "a",
        &format!("/pub/app/{}", "p".repeat(23)),
    );
    good.label = Some("ééé".into()); // Six bytes, exactly the configured limit.
    let mut lines = vec![good.clone()];
    for invalid in [
        "y".repeat(51),
        "y".repeat(53),
        "Y".repeat(52),
        "0".repeat(52),
    ] {
        let mut bad = good.clone();
        bad.author = invalid;
        lines.push(bad);
    }
    for label in ["éééé", "", "a\0b"] {
        let mut bad = good.clone();
        bad.label = Some(label.into());
        lines.push(bad);
    }
    for path in [
        format!("{}x", good.object_path),
        "".into(),
        "/pub/\0".into(),
    ] {
        let mut bad = good.clone();
        bad.op = Op::Del; // Truncating the oversized key would delete the good reference.
        bad.object_path = path;
        lines.push(bad);
    }
    // A URI the URL parser refuses (the port) keeps its text, and PostgreSQL stores no NUL: the
    // line is rejected, never an error that holds the cursor.
    for uri in [
        "http://example.org:99999/\0",
        "http://exa\0mple.org/",
        "http://[::1\0]/",
    ] {
        let mut bad = good.clone();
        bad.uri = uri.into();
        lines.push(bad);
    }
    let end = lines.len() as i64;
    let page = FeedPage {
        page: Changes {
            lines,
            next_cursor: end,
            skipped: Default::default(),
        },
        epoch: None,
        length: end,
    };
    assert!(
        ingest::apply(&pool, "fixture", &saved, &page, &limits, &metrics)
            .await
            .unwrap()
    );
    assert_eq!(ingest::cursor(&pool, "fixture").await.unwrap().cursor, end);
    assert_eq!(refs(&pool).await, 1);
    let stored: (String, String) = sqlx::query_as("SELECT label, object_path FROM reference")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, (good.label.unwrap(), ingest::TAG_PATH.into()));
    for (reason, count) in [("author", 4), ("label", 3), ("object_path", 3), ("uri", 3)] {
        assert_eq!(
            metrics.ingest_rejected.with_label_values(&[reason]).get(),
            count
        );
    }
    assert!(
        !ingest::apply(&pool, "fixture", &saved, &page, &limits, &metrics)
            .await
            .unwrap()
    );
    assert_eq!(
        metrics.ingest_rejected.with_label_values(&["author"]).get(),
        4
    );
    assert!(metrics
        .encode()
        .unwrap()
        .contains("pinakes_ingest_rejected_total{reason=\"object_path\"} 3"));
}

#[sqlx::test(migrations = "../../migrations")]
async fn rejected_counts_follow_commit_and_concurrent_cursor_fencing(pool: PgPool) {
    let limits = IngestConfig::default();
    let metrics = Metrics::new().unwrap();
    let saved = ingest::cursor(&pool, "fixture").await.unwrap();
    let mut rejected = change("https://example.org/rejected", "a", "/pub/a");
    rejected.author = "invalid".into();
    let invalid = change("https://example.org/rollback", "a", "/pub/b");
    // Force an actual storage failure after the rejected line: an identity failure is skipped,
    // not rolled back.
    sqlx::query("ALTER TABLE resource ADD CONSTRAINT rollback_fixture CHECK(uri<>'https://example.org/rollback')")
        .execute(&pool).await.unwrap();
    let mut page = FeedPage {
        page: Changes {
            lines: vec![rejected, invalid],
            next_cursor: 2,
            skipped: Default::default(),
        },
        epoch: None,
        length: 2,
    };
    assert!(
        ingest::apply(&pool, "fixture", &saved, &page, &limits, &metrics)
            .await
            .is_err()
    );
    assert_eq!(
        metrics.ingest_rejected.with_label_values(&["author"]).get(),
        0
    );
    assert_eq!(ingest::cursor(&pool, "fixture").await.unwrap().cursor, 0);
    page.page.lines.pop();
    page.page.next_cursor = 1;
    page.length = 1;
    let (a, b) = tokio::join!(
        ingest::apply(&pool, "fixture", &saved, &page, &limits, &metrics),
        ingest::apply(&pool, "fixture", &saved, &page, &limits, &metrics)
    );
    assert_ne!(a.unwrap(), b.unwrap());
    assert_eq!(
        metrics.ingest_rejected.with_label_values(&["author"]).get(),
        1
    );
    assert_eq!(ingest::cursor(&pool, "fixture").await.unwrap().cursor, 1);
    assert_eq!(refs(&pool).await, 0);
    let resources: i64 = sqlx::query_scalar("SELECT count(*) FROM resource")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(resources, 0);
}
struct FakeResolver {
    fail: bool,
}
struct DeferredResolver(&'static str);
#[async_trait::async_trait]
impl Resolver for DeferredResolver {
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(60)
    }
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, _: &str) -> anyhow::Result<ResourceMeta> {
        Err(pinakes_core::resolver::RetryLater {
            class: self.0,
            seconds: 60,
        }
        .into())
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn timeout_escalation_is_durable_fenced_and_resets(pool: PgPool) {
    let cfg = QueueConfig {
        timeout_grace: 3,
        max_failures: 2,
        backoff_secs: 30,
        max_backoff_secs: 240,
        ..Default::default()
    };
    let uri = "https://example.org/tarpit";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    let accepted = ResourceMeta::new(uri, "web", 3600);
    store::save_document(&pool, &id, 0, &accepted)
        .await
        .unwrap();
    let before: serde_json::Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut old = None;
    for (streak, attempts, delay) in [
        (1, 0, 60),
        (2, 0, 120),
        (3, 0, 240),
        (4, 1, 240),
        (5, 2, 240),
    ] {
        sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        queue::run_job(&pool, &DeferredResolver("timeout"), &cfg, &job)
            .await
            .unwrap();
        if let Some(old) = old.as_ref() {
            queue::run_job(&pool, &DeferredResolver("timeout"), &cfg, old)
                .await
                .unwrap();
        }
        old = Some(job);
        let row: (i32,i32,bool,f64,serde_json::Value) = sqlx::query_as("SELECT timeout_streak,attempts,dead_letter,extract(epoch FROM next_attempt_at-now())::float8,doc FROM resource WHERE id=$1").bind(&id).fetch_one(&pool).await.unwrap();
        assert_eq!((row.0, row.1, row.2), (streak, attempts, attempts == 2));
        assert!(
            row.3 <= delay as f64 && row.3 > delay as f64 - 2.0,
            "{row:?}"
        );
        assert_eq!(row.4, before);
    }
    assert!(queue::claim(&pool, "web", &cfg).await.unwrap().is_none());
    let uri = "https://example.org/recovery";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    for (kind, expected) in [
        ("timeout", 1),
        // A 5xx starts a streak of its own in the column, which a timeout then starts over.
        ("http_5xx", 1),
        ("timeout", 1),
        ("success", 0),
        ("timeout", 1),
        ("parse", 0),
        ("timeout", 1),
    ] {
        sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        if matches!(kind, "success" | "parse") {
            queue::run_job(
                &pool,
                &FakeResolver {
                    fail: kind == "parse",
                },
                &cfg,
                &job,
            )
            .await
            .unwrap();
        } else {
            queue::run_job(&pool, &DeferredResolver(kind), &cfg, &job)
                .await
                .unwrap();
        }
        let actual: i32 = sqlx::query_scalar("SELECT timeout_streak FROM resource WHERE id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(actual, expected, "{kind}");
    }
}
#[async_trait::async_trait]
impl Resolver for FakeResolver {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        if self.fail {
            anyhow::bail!("backend unavailable");
        }
        let mut doc = ResourceMeta::new(uri, "web", 100);
        doc.name = Some("Resolved once".into());
        Ok(doc)
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(100)
    }
}
/// An upstream that refuses the first `refusals` connections (a real refused connection through
/// the HTTP client, to a closed local port) and then answers 200, and counts the requests.
struct Refusing {
    refusals: std::sync::atomic::AtomicUsize,
    asked: std::sync::atomic::AtomicUsize,
    closed: std::net::SocketAddr,
}
impl Refusing {
    fn new(refusals: usize) -> std::sync::Arc<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = listener.local_addr().unwrap();
        drop(listener);
        std::sync::Arc::new(Self {
            refusals: refusals.into(),
            asked: Default::default(),
            closed,
        })
    }
    fn asked(&self) -> usize {
        self.asked.load(std::sync::atomic::Ordering::SeqCst)
    }
}
#[async_trait::async_trait]
impl pinakes_core::resolver::egress::Transport for Refusing {
    async fn get(
        &self,
        url: &url::Url,
        addresses: &[std::net::SocketAddr],
    ) -> anyhow::Result<pinakes_core::resolver::egress::Fetched> {
        self.get_with(url, addresses, &Default::default()).await
    }
    async fn get_with(
        &self,
        url: &url::Url,
        _: &[std::net::SocketAddr],
        options: &pinakes_core::resolver::egress::FetchOptions,
    ) -> anyhow::Result<pinakes_core::resolver::egress::Fetched> {
        use std::sync::atomic::Ordering::SeqCst;
        self.asked.fetch_add(1, SeqCst);
        if self
            .refusals
            .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return pinakes_core::resolver::egress::PinnedTransport
                .get_with(url, &[self.closed], options)
                .await;
        }
        Ok(common::fetched(
            url.clone(),
            200,
            "text/html".into(),
            b"<html></html>".to_vec(),
        ))
    }
}
/// A resolver that fetches its link through Egress: any answer is a page.
struct Fetching(pinakes_core::resolver::egress::Egress);
#[async_trait::async_trait]
impl Resolver for Fetching {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        self.0.fetch(uri).await?;
        let mut doc = ResourceMeta::new(uri, "web", 86400);
        doc.set_type("WebPage");
        doc.name = Some("Read after all".into());
        Ok(doc)
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
fn fetching(upstream: std::sync::Arc<Refusing>) -> Fetching {
    Fetching(pinakes_core::resolver::egress::Egress::with_backends(
        common::unpaced_egress_config(),
        std::sync::Arc::new(PublicDns),
        upstream,
    ))
}
/// One row's queue state: streak, attempts, dead letter, seconds to the next try, status,
/// last error.
async fn queue_row(pool: &PgPool, id: &str) -> (i32, i32, bool, f64, String, Option<String>) {
    sqlx::query_as("SELECT timeout_streak,attempts,dead_letter,extract(epoch FROM next_attempt_at-now())::float8,status,last_error FROM resource WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}
async fn run_due(pool: &PgPool, id: &str, resolver: &dyn Resolver, cfg: &QueueConfig) {
    sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    let job = queue::claim(pool, "web", cfg).await.unwrap().unwrap();
    assert_eq!(job.id, id);
    queue::run_job(pool, resolver, cfg, &job).await.unwrap();
}
/// A refused connection says nothing about the link: however many come in a row, the link is
/// read again with the capped backoff and never dead-letters, and `attempts` stays as it was.
/// A link with no card shows `error` once the streak reaches `max_failures`; when the upstream
/// answers again the card is read and the streak is gone.
#[sqlx::test(migrations = "../../migrations")]
async fn a_refused_connection_retries_and_never_dead_letters(pool: PgPool) {
    let cfg = QueueConfig {
        max_failures: 2,
        backoff_secs: 30,
        max_backoff_secs: 240,
        ..Default::default()
    };
    let upstream = Refusing::new(7);
    let resolver = fetching(upstream.clone());
    let id = store::ensure_resource(&pool, "https://books.example/isbn/9780141036144")
        .await
        .unwrap();
    for (streak, delay, status) in [
        (1, 30, "pending"),
        (2, 60, "error"),
        (3, 120, "error"),
        (4, 240, "error"),
        (5, 240, "error"),
        (6, 240, "error"),
        (7, 240, "error"),
    ] {
        run_due(&pool, &id, &resolver, &cfg).await;
        let row = queue_row(&pool, &id).await;
        assert_eq!(
            (row.0, row.1, row.2, row.4.as_str(), row.5.as_deref()),
            (streak, 0, false, status, Some("connect")),
            "{row:?}"
        );
        assert!(
            row.3 <= delay as f64 && row.3 > delay as f64 - 2.0,
            "{row:?}"
        );
        if streak == 3 {
            // Egress's own waits between refusals (its host budget, a cached failure) keep the
            // streak, so the backoff still grows and the host is not asked faster.
            for wait in ["rate_limited", "discovery_cached"] {
                run_due(&pool, &id, &DeferredResolver(wait), &cfg).await;
                let row = queue_row(&pool, &id).await;
                assert_eq!(
                    (row.0, row.1, row.2, row.4.as_str(), row.5.as_deref()),
                    (3, 0, false, "error", Some("connect")),
                    "{wait} {row:?}"
                );
            }
        }
    }
    assert_eq!(upstream.asked(), 7);
    // The upstream is back: the card is read and the streak is gone.
    run_due(&pool, &id, &resolver, &cfg).await;
    let row = queue_row(&pool, &id).await;
    assert_eq!(
        (row.0, row.1, row.2, row.4.as_str(), row.5.as_deref()),
        (0, 0, false, "ok", None),
        "{row:?}"
    );
    assert_eq!(upstream.asked(), 8);
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name.as_deref(), Some("Read after all"));
    // A card that was read keeps its card and `ok` through refused refreshes.
    let upstream = Refusing::new(4);
    let resolver = fetching(upstream.clone());
    let before: serde_json::Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    for streak in 1..=4 {
        run_due(&pool, &id, &resolver, &cfg).await;
        let row = queue_row(&pool, &id).await;
        assert_eq!(
            (row.0, row.1, row.2, row.4.as_str()),
            (streak, 0, false, "ok"),
            "{row:?}"
        );
    }
    let after: serde_json::Value = sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, before);
}
/// Name lookups that fail while `failures` lasts, then answer a public address.
struct FailingLookups(std::sync::atomic::AtomicUsize);
#[async_trait::async_trait]
impl pinakes_core::resolver::egress::Dns for FailingLookups {
    async fn lookup(&self, _: &str, port: u16) -> anyhow::Result<Vec<std::net::SocketAddr>> {
        use std::sync::atomic::Ordering::SeqCst;
        anyhow::ensure!(
            self.0
                .try_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                .is_err(),
            "no such name"
        );
        Ok(vec![std::net::SocketAddr::new(
            [93, 184, 216, 34].into(),
            port,
        )])
    }
}
/// A host's name that does not resolve says nothing about the link, but the name may be gone for
/// good: it waits as an upstream outage does. A short outage leaves the link to be read again
/// with the capped backoff, `attempts` as it was and a stored card `ok` and unchanged; a name
/// that has not resolved for three days dead-letters. A `dns` class a resolver names itself (a
/// Pubky key with no PKARR record) is an answer about the link and is charged.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_name_lookup_waits_as_an_outage(pool: PgPool) {
    use std::sync::atomic::Ordering::SeqCst;
    let cfg = QueueConfig {
        max_failures: 2,
        backoff_secs: 30,
        max_backoff_secs: 240,
        ..Default::default()
    };
    let lookups = std::sync::Arc::new(FailingLookups(3.into()));
    let resolver = Fetching(pinakes_core::resolver::egress::Egress::with_backends(
        common::unpaced_egress_config(),
        lookups.clone(),
        Refusing::new(0),
    ));
    let id = store::ensure_resource(&pool, "https://books.example/isbn/9780141036144")
        .await
        .unwrap();
    for (streak, status) in [(1, "pending"), (2, "error"), (3, "error")] {
        run_due(&pool, &id, &resolver, &cfg).await;
        let row = queue_row(&pool, &id).await;
        assert_eq!(
            (row.0, row.1, row.2, row.4.as_str(), row.5.as_deref()),
            (streak, 0, false, status, Some("dns")),
            "{row:?}"
        );
    }
    // The name resolves again: the card is read and the streak is gone.
    run_due(&pool, &id, &resolver, &cfg).await;
    let row = queue_row(&pool, &id).await;
    assert_eq!(
        (row.0, row.1, row.2, row.4.as_str(), row.5.as_deref()),
        (0, 0, false, "ok", None),
        "{row:?}"
    );
    // A stored card keeps its card and `ok` through a short outage.
    let doc = |pool: PgPool, id: String| async move {
        sqlx::query_scalar::<_, serde_json::Value>("SELECT doc FROM resource WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = doc(pool.clone(), id.clone()).await;
    lookups.0.store(4, SeqCst);
    for streak in 1..=4 {
        run_due(&pool, &id, &resolver, &cfg).await;
        let row = queue_row(&pool, &id).await;
        assert_eq!(
            (row.0, row.1, row.2, row.4.as_str(), row.5.as_deref()),
            (streak, 0, false, "ok", Some("dns")),
            "{row:?}"
        );
    }
    assert_eq!(doc(pool.clone(), id.clone()).await, before);
    // A `dns` class a resolver names is charged.
    run_due(&pool, &id, &FailingAs("dns"), &cfg).await;
    let row = queue_row(&pool, &id).await;
    assert_eq!(
        (row.0, row.1, row.5.as_deref()),
        (0, 1, Some("dns")),
        "{row:?}"
    );
    // A name that has not resolved for three days dead-letters (at the defaults, the 79th failed
    // lookup in a row); the 78th still leaves the card `ok`.
    let defaults = QueueConfig::default();
    sqlx::query("UPDATE resource SET timeout_streak=77,last_error='dns',status='ok' WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    lookups.0.store(2, SeqCst);
    run_due(&pool, &id, &resolver, &defaults).await;
    let row = queue_row(&pool, &id).await;
    assert_eq!((row.0, row.2, row.4.as_str()), (78, false, "ok"), "{row:?}");
    run_due(&pool, &id, &resolver, &defaults).await;
    let row = queue_row(&pool, &id).await;
    assert_eq!(
        (row.0, row.2, row.4.as_str(), row.5.as_deref()),
        (79, true, "error", Some("dns")),
        "{row:?}"
    );
}
/// A resolver that fails with one stored error kind.
struct FailingAs(&'static str);
#[async_trait::async_trait]
impl Resolver for FailingAs {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, _: &str) -> anyhow::Result<ResourceMeta> {
        Err(match self.0 {
            "wall" => pinakes_core::resolver::interstitial::Blocked.into(),
            "parse" => anyhow::anyhow!("no card in this page"),
            class => anyhow::Error::new(pinakes_core::resolver::ErrorClass(class))
                .context("named by the resolver"),
        })
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(60)
    }
}
/// Answers about the link still dead-letter at `max_failures`, as before: a 4xx, a wall, a page
/// with no card, and a `connect` class a resolver names itself (a PKARR relay or a key-pinned
/// homeserver), which is no refused connection. Refused connections before them bring none of
/// them nearer to the dead letter.
#[sqlx::test(migrations = "../../migrations")]
async fn answers_about_the_link_still_dead_letter(pool: PgPool) {
    let cfg = QueueConfig {
        max_failures: 2,
        backoff_secs: 30,
        max_backoff_secs: 240,
        ..Default::default()
    };
    for (n, (kind, status)) in [
        ("http_4xx", "error"),
        ("wall", "unreachable"),
        ("parse", "error"),
        ("connect", "error"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = store::ensure_resource(&pool, &format!("https://site.example/{n}"))
            .await
            .unwrap();
        // Three refused connections first: none of them counts.
        let resolver = fetching(Refusing::new(3));
        for _ in 0..3 {
            run_due(&pool, &id, &resolver, &cfg).await;
        }
        assert_eq!(queue_row(&pool, &id).await.1, 0, "{kind}");
        run_due(&pool, &id, &FailingAs(kind), &cfg).await;
        let row = queue_row(&pool, &id).await;
        assert_eq!(
            (row.0, row.1, row.2, row.4.as_str(), row.5.as_deref()),
            (0, 1, false, status, Some(kind)),
            "{kind} {row:?}"
        );
        run_due(&pool, &id, &FailingAs(kind), &cfg).await;
        let row = queue_row(&pool, &id).await;
        assert_eq!(
            (row.1, row.2, row.4.as_str(), row.5.as_deref()),
            (2, true, status, Some(kind)),
            "{kind} {row:?}"
        );
        assert!(
            queue::claim(&pool, "web", &cfg).await.unwrap().is_none(),
            "{kind}"
        );
    }
}
#[sqlx::test(migrations = "../../migrations")]
async fn durable_queue_backoff_dead_letter_refresh_and_fencing(pool: PgPool) {
    let cfg = QueueConfig {
        max_failures: 2,
        backoff_secs: 60,
        max_backoff_secs: 300,
        ..Default::default()
    };
    let id = store::ensure_resource(&pool, "https://example.org/")
        .await
        .unwrap();
    let first = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert!(queue::claim(&pool, "web", &cfg).await.unwrap().is_none());
    queue::run_job(&pool, &FakeResolver { fail: true }, &cfg, &first)
        .await
        .unwrap();
    assert!(queue::claim(&pool, "web", &cfg).await.unwrap().is_none());
    let seconds: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM next_attempt_at-now())::float8 FROM resource",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // The first backoff, less the time since the failure was written (half of it at most, so a
    // slow machine does not fail this).
    assert!(seconds > 30.0 && seconds <= 60.0, "{seconds}");
    sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    let second = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    queue::run_job(&pool, &FakeResolver { fail: true }, &cfg, &second)
        .await
        .unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT dead_letter FROM resource")
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    // Repeated preview requests cannot revive dead letters or reset backoff.
    store::ensure_resource(&pool, "https://example.org/#fragment")
        .await
        .unwrap();
    assert!(queue::claim(&pool, "web", &cfg).await.unwrap().is_none());
    assert_eq!(queue::backoff(&cfg, 1), 60);
    assert_eq!(queue::backoff(&cfg, 2), 120);
    assert_eq!(queue::backoff(&cfg, 99), 300);
    sqlx::query("UPDATE resource SET dead_letter=false,next_attempt_at=now(),attempts=0")
        .execute(&pool)
        .await
        .unwrap();
    let third = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    // A worker whose link was claimed again since (`first`, two claims ago) writes nothing.
    queue::run_job(&pool, &FakeResolver { fail: false }, &cfg, &first)
        .await
        .unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM resource")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "error");
    queue::run_job(&pool, &FakeResolver { fail: false }, &cfg, &third)
        .await
        .unwrap();
    assert!(queue::claim(&pool, "web", &cfg).await.unwrap().is_none());
    sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 second',refresh_at=now()-interval '1 second'").execute(&pool).await.unwrap();
    assert_eq!(
        queue::claim(&pool, "web", &cfg).await.unwrap().unwrap().id,
        id
    );
}
/// A lease that ran out (its worker died, or hangs) is taken by the next claim, once; a held
/// lease is not. The worker that held the old lease is fenced by the claim's generation: what it
/// finishes afterwards, as a card or as a failure, changes nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn an_expired_lease_is_retaken_once_and_the_old_worker_is_fenced(pool: PgPool) {
    let cfg = QueueConfig::default();
    let id = store::ensure_resource(&pool, "https://example.org/leased")
        .await
        .unwrap();
    let old = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(old.id, id);
    // A lease that still holds keeps every other worker out.
    assert!(queue::claim(&pool, "web", &cfg).await.unwrap().is_none());
    sqlx::query("UPDATE resource SET lease_until=now()-interval '1 second' WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let new = queue::claim(&pool, "web", &cfg)
        .await
        .unwrap()
        .expect("an expired lease is claimed again");
    assert_eq!(
        (new.id.as_str(), new.generation),
        (id.as_str(), old.generation + 1)
    );
    assert!(
        queue::claim(&pool, "web", &cfg).await.unwrap().is_none(),
        "the expired lease was taken twice"
    );
    // The link's status, attempts, whether a lease holds it, generation and last error.
    let row = || {
        let (pool, id) = (pool.clone(), id.clone());
        async move {
            sqlx::query_as::<_, (String, i32, bool, i64, Option<String>)>(
                "SELECT status,attempts,coalesce(lease_until>now(),false),generation,last_error FROM resource WHERE id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let held = ("pending".to_owned(), 0, true, new.generation, None);
    assert_eq!(row().await, held);
    // The old worker finishes late, with a card and then with a failure: neither is written,
    // and the new worker's lease stays.
    queue::run_job(&pool, &FakeResolver { fail: false }, &cfg, &old)
        .await
        .unwrap();
    assert_eq!(row().await, held);
    queue::run_job(&pool, &FakeResolver { fail: true }, &cfg, &old)
        .await
        .unwrap();
    queue::failed(&pool, &old, &cfg, "parse").await.unwrap();
    assert_eq!(row().await, held);
    let name = || {
        let (pool, id) = (pool.clone(), id.clone());
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT doc->>'name' FROM resource WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(name().await, None, "the fenced worker stored a card");
    // The worker that holds the lease finishes the job.
    queue::run_job(&pool, &FakeResolver { fail: false }, &cfg, &new)
        .await
        .unwrap();
    let done = row().await;
    assert_eq!((done.0.as_str(), done.1), ("ok", 0));
    assert_eq!(name().await.as_deref(), Some("Resolved once"));
    assert!(queue::claim(&pool, "web", &cfg).await.unwrap().is_none());
}
#[sqlx::test(migrations = "../../migrations")]
async fn documents_promote_spatial_time_type_and_category_columns(pool: PgPool) {
    let id = store::ensure_resource(&pool, "https://example.org/")
        .await
        .unwrap();
    let cfg = QueueConfig::default();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let mut doc = ResourceMeta::new("https://example.org/", "web", 60);
    doc.set_type("MusicEvent");
    doc.location = Some(pinakes_core::model::Point {
        lat: 46.0,
        lon: 8.0,
    });
    doc.start = Some(Utc::now());
    doc.category = Some("music".into());
    store::save_document(&pool, &id, job.generation, &doc)
        .await
        .unwrap();
    let (lat, lon, ty, cat): (f64, f64, String, String) =
        sqlx::query_as("SELECT ST_Y(point),ST_X(point),type,category FROM resource")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((lat, lon), (46.0, 8.0));
    assert_eq!(ty, "MusicEvent");
    assert_eq!(cat, "music");
    assert_eq!(doc.status, Status::Ok);
    let value: bool = sqlx::query_scalar(
        "SELECT type_path @> ARRAY['Event'] AND start_at IS NOT NULL FROM resource",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(value);
}

struct MissingResolver;
#[async_trait::async_trait]
impl Resolver for MissingResolver {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        let mut doc = ResourceMeta::new(uri, "web", 86400);
        doc.status = Status::Missing;
        Ok(doc)
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
#[sqlx::test(migrations = "../../migrations")]
async fn missing_responses_get_short_refresh_without_losing_references(pool: PgPool) {
    let a = change("https://example.org/missing", "a", "/pub/app/tags/a");
    batch(&pool, vec![a], Some("one")).await;
    let cfg = QueueConfig {
        missing_ttl_secs: 60,
        ..Default::default()
    };
    let (a, b) = tokio::join!(
        queue::claim(&pool, "web", &cfg),
        queue::claim(&pool, "web", &cfg)
    );
    let jobs: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
    assert_eq!(jobs.len(), 1);
    queue::run_job(&pool, &MissingResolver, &cfg, &jobs[0])
        .await
        .unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM resource")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "pending");
    tokio::time::sleep(Duration::from_millis(2)).await;
    sqlx::query("UPDATE resource SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    let next = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    queue::run_job(&pool, &MissingResolver, &cfg, &next)
        .await
        .unwrap();
    let (status,ttl,seconds):(String,i32,f64)=sqlx::query_as("SELECT status,(doc->>'ttl_secs')::int,extract(epoch FROM refresh_at-now())::float8 FROM resource").fetch_one(&pool).await.unwrap();
    assert_eq!(status, "missing");
    assert_eq!(ttl, 3600);
    assert!(seconds > 3590.0 && seconds <= 3600.0);
    assert_eq!(refs(&pool).await, 1);
}
/// The row's wait after one missing answer: its status, attempts, missing streak, error class and
/// seconds to its next attempt.
async fn parked(pool: &PgPool) -> (String, i32, i32, Option<String>, f64) {
    sqlx::query_as("SELECT status,attempts,missing_streak,last_error,extract(epoch FROM next_attempt_at-now())::float8 FROM resource")
        .fetch_one(pool)
        .await
        .unwrap()
}
/// A preview of a link that is not there (on stable, a made-up job posting and toot): its first
/// missing answer left it `pending` for exactly an hour, with no attempt, error, log line or
/// metric. A link with no accepted card has nothing to keep: the fetch that confirms it comes
/// after the first backoff, the wait says why, and `POST /v1/resolve` says when to ask again.
#[sqlx::test(migrations = "../../migrations")]
async fn a_new_link_s_first_missing_answer_is_confirmed_soon(pool: PgPool) {
    use tower::ServiceExt;
    let uri = "https://example.org/jobs/4000000000";
    let a = change(uri, "a", "/pub/app/tags/a");
    batch(&pool, vec![a], Some("one")).await;
    let cfg = QueueConfig::default();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    queue::run_job(&pool, &MissingResolver, &cfg, &job)
        .await
        .unwrap();
    let (status, attempts, streak, error, wait) = parked(&pool).await;
    assert_eq!(
        (status.as_str(), attempts, streak, error.as_deref()),
        ("pending", 0, 1, Some("missing_unconfirmed"))
    );
    assert!(
        wait > 0.0 && wait <= cfg.backoff_secs as f64,
        "{wait} s, not an hour"
    );
    // Asked again meanwhile: 202, and when to ask again.
    let app = pinakes_core::api::router(
        pinakes_core::api::AppState::new(pool.clone(), Default::default()).unwrap(),
    );
    let mut request = axum::http::Request::post("/v1/resolve")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(format!(r#"{{"uri":"{uri}"}}"#)))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.2:1234".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
    let retry: u64 = response.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=cfg.backoff_secs).contains(&retry), "{retry}");
    // The second fresh fetch confirms it.
    tokio::time::sleep(Duration::from_millis(2)).await;
    sqlx::query("UPDATE resource SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    queue::run_job(&pool, &MissingResolver, &cfg, &job)
        .await
        .unwrap();
    let (status, _, _, error, _) = parked(&pool).await;
    assert_eq!((status.as_str(), error), ("missing", None));
}
/// An upstream that answers each request with the next status, and counts the requests.
struct Upstream {
    answers: std::sync::Mutex<Vec<u16>>,
    asked: std::sync::atomic::AtomicUsize,
}
#[async_trait::async_trait]
impl pinakes_core::resolver::egress::Transport for Upstream {
    async fn get(
        &self,
        url: &url::Url,
        addresses: &[std::net::SocketAddr],
    ) -> anyhow::Result<pinakes_core::resolver::egress::Fetched> {
        self.get_with(url, addresses, &Default::default()).await
    }
    async fn get_with(
        &self,
        url: &url::Url,
        _: &[std::net::SocketAddr],
        _: &pinakes_core::resolver::egress::FetchOptions,
    ) -> anyhow::Result<pinakes_core::resolver::egress::Fetched> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let status = self.answers.lock().unwrap().remove(0);
        Ok(pinakes_core::resolver::egress::Fetched {
            retry_after_secs: if status == 503 { 120 } else { 60 },
            ..common::fetched(
                url.clone(),
                status,
                "application/json".into(),
                b"{}".to_vec(),
            )
        })
    }
}
/// A resolver that never answers.
struct Unanswered;
#[async_trait::async_trait]
impl pinakes_core::resolver::egress::Dns for Unanswered {
    async fn lookup(&self, _: &str, _: u16) -> anyhow::Result<Vec<std::net::SocketAddr>> {
        std::future::pending().await
    }
}
/// A resolver that reads its link through Egress's discovery cache, as the official sources do
/// (GitHub's, say): a 404 is missing, anything else a page.
struct Discovering(pinakes_core::resolver::egress::Egress);
#[async_trait::async_trait]
impl Resolver for Discovering {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        let fetched = self.0.discover(uri, &Default::default(), 3600).await?;
        let mut doc = ResourceMeta::new(uri, "web", 86400);
        if fetched.status == 404 {
            doc.status = Status::Missing;
        } else {
            doc.set_type("WebPage");
            doc.name = Some("Here after all".into());
        }
        Ok(doc)
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
/// The fetch that confirms a missing answer asks the upstream again, whatever Egress cached
/// (a 404 for five minutes, past the 30-second retry): a cached 404 never confirms `missing`
/// after one upstream request. A link back meanwhile is
/// read; two real 404s make it missing.
#[sqlx::test(migrations = "../../migrations")]
async fn a_confirmation_asks_the_upstream_again(pool: PgPool) {
    let cfg = QueueConfig::default();
    for (n, answers, status) in [(0, [404, 200], "ok"), (1, [404, 404], "missing")] {
        let uri = format!("https://example.org/repo/{n}");
        batch(
            &pool,
            vec![change(&uri, "a", "/pub/app/tags/a")],
            Some("one"),
        )
        .await;
        let upstream = std::sync::Arc::new(Upstream {
            answers: std::sync::Mutex::new(answers.to_vec()),
            asked: Default::default(),
        });
        let resolver = Discovering(pinakes_core::resolver::egress::Egress::with_backends(
            Default::default(),
            std::sync::Arc::new(PublicDns),
            upstream.clone(),
        ));
        let row = |pool: PgPool, uri: String| async move {
            sqlx::query_as::<_, (String, i32)>(
                "SELECT status,missing_streak FROM resource WHERE uri=$1",
            )
            .bind(uri)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        queue::run_job(&pool, &resolver, &cfg, &job).await.unwrap();
        assert_eq!(row(pool.clone(), uri.clone()).await, ("pending".into(), 1));
        // The retry, within the five minutes Egress keeps the 404.
        sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE uri=$1")
            .bind(&uri)
            .execute(&pool)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        queue::run_job(&pool, &resolver, &cfg, &job).await.unwrap();
        assert_eq!(
            upstream.asked.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "{uri}"
        );
        assert_eq!(row(pool.clone(), uri.clone()).await.0, status, "{uri}");
    }
}
/// A resolver whose links share one endpoint, as the portal adapter's events share their feed:
/// a 404 is missing, and a 503 the wait its `Retry-After` names.
struct Shared(pinakes_core::resolver::egress::Egress);
#[async_trait::async_trait]
impl Resolver for Shared {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        let fetched = self
            .0
            .discover("https://portal.example.org/feed", &Default::default(), 3600)
            .await?;
        let mut doc = ResourceMeta::new(uri, "web", 86400);
        match fetched.status {
            404 => doc.status = Status::Missing,
            503 => {
                return Err(pinakes_core::resolver::RetryLater {
                    class: "http_5xx",
                    seconds: fetched.retry_after_secs,
                }
                .into())
            }
            _ => doc.set_type("Event"),
        }
        Ok(doc)
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
/// A confirmation never cuts a named wait short: two links on
/// one endpoint await confirmation; the first's asks again and gets a real 503 with
/// `Retry-After: 120`, which discovery keeps; the second's takes that answer, its wait, and asks
/// nothing. A cached answer that names no wait is asked again.
#[sqlx::test(migrations = "../../migrations")]
async fn a_confirmation_keeps_the_wait_an_upstream_named(pool: PgPool) {
    let cfg = QueueConfig::default();
    for n in 0..2 {
        let uri = format!("https://portal.example.org/events/{n}");
        batch(
            &pool,
            vec![change(&uri, "a", "/pub/app/tags/a")],
            Some("one"),
        )
        .await;
    }
    // The feed answers 404, then 503: a third request fails the test.
    let upstream = std::sync::Arc::new(Upstream {
        answers: std::sync::Mutex::new(vec![404, 503]),
        asked: Default::default(),
    });
    let resolver = Shared(pinakes_core::resolver::egress::Egress::with_backends(
        Default::default(),
        std::sync::Arc::new(PublicDns),
        upstream.clone(),
    ));
    let asked = || upstream.asked.load(std::sync::atomic::Ordering::SeqCst);
    // Both read the 404 (the second from the cache): one missing answer each.
    for _ in 0..2 {
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        queue::run_job(&pool, &resolver, &cfg, &job).await.unwrap();
    }
    assert_eq!(asked(), 1);
    let streaks: Vec<i32> = sqlx::query_scalar(
        "SELECT missing_streak FROM resource WHERE status='pending' ORDER BY uri",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(streaks, [1, 1]);
    // Both confirmations at once: the first asks again (503), the second takes its wait.
    sqlx::query("UPDATE resource SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    for _ in 0..2 {
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        let _ = queue::run_job(&pool, &resolver, &cfg, &job).await;
    }
    assert_eq!(asked(), 2, "the named wait was cut short");
    let rows: Vec<(String, Option<String>, f64)> = sqlx::query_as(
        "SELECT status,last_error,extract(epoch FROM next_attempt_at-now())::float8 FROM resource ORDER BY uri",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for (status, error, wait) in rows {
        assert_eq!(status, "pending");
        assert_eq!(error.as_deref(), Some("http_5xx"));
        assert!(wait > 60.0, "{wait}");
    }
}
/// A link with an accepted card keeps it through one missing answer, for an hour, as before.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_s_first_missing_answer_keeps_it_for_an_hour(pool: PgPool) {
    let a = change("https://example.org/was-here", "a", "/pub/app/tags/a");
    batch(&pool, vec![a], Some("one")).await;
    let cfg = QueueConfig::default();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let mut doc = ResourceMeta::new(&job.uri, "web", 86400);
    doc.set_type("WebPage");
    doc.name = Some("Was here".into());
    store::save_document(&pool, &job.id, job.generation, &doc)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    queue::run_job(&pool, &MissingResolver, &cfg, &job)
        .await
        .unwrap();
    let (status, attempts, streak, error, wait) = parked(&pool).await;
    assert_eq!(
        (status.as_str(), attempts, streak, error.as_deref()),
        ("ok", 0, 1, Some("missing_unconfirmed"))
    );
    assert!(wait > 3590.0 && wait <= 3600.0, "{wait}");
}
/// A resolver that answers an upstream failure with the given HTTP status, as the web resolver
/// does for a 5xx, a 429 or another error status.
struct FailingResolver(u16);
#[async_trait::async_trait]
impl Resolver for FailingResolver {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        let mut doc = ResourceMeta::new(uri, "web", 86400);
        doc.status = Status::Error;
        doc.http_status = Some(self.0);
        Ok(doc)
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
/// An upstream failure is recorded by its HTTP status (`http_5xx`, `http_4xx`), never as a parser
/// failure: on stable, three sites that answered errors for ten minutes were dead-lettered as
/// `parse`.
#[sqlx::test(migrations = "../../migrations")]
async fn an_upstream_failure_is_recorded_by_its_status(pool: PgPool) {
    let a = change("https://example.org/flaky", "a", "/pub/app/tags/a");
    batch(&pool, vec![a], Some("one")).await;
    let cfg = QueueConfig::default();
    for (status, class) in [(503, "http_5xx"), (429, "http_4xx")] {
        sqlx::query("UPDATE resource SET next_attempt_at=now()")
            .execute(&pool)
            .await
            .unwrap();
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        let _ = queue::run_job(&pool, &FailingResolver(status), &cfg, &job).await;
        let error: Option<String> = sqlx::query_scalar("SELECT last_error FROM resource")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(error.as_deref(), Some(class), "{status}");
    }
}
/// The JSON log lines down to debug, from a process-wide subscriber: a thread-local one misses events
/// while other tests run (the callsites' interest is cached for the whole process). A test finds
/// its lines by its resource.
fn log_lines() -> Lines {
    static LINES: std::sync::OnceLock<Lines> = std::sync::OnceLock::new();
    LINES
        .get_or_init(|| {
            let lines = Lines::default();
            let writer = lines.clone();
            let subscriber = tracing_subscriber::fmt()
                .json()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(move || writer.clone())
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
            lines
        })
        .clone()
}
/// A resolver whose fetch fails as reqwest reports it outside the egress: the error names the
/// URL, query and all.
struct UnreachableResolver;
#[async_trait::async_trait]
impl Resolver for UnreachableResolver {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, _: &str) -> anyhow::Result<ResourceMeta> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let error = reqwest::get(format!("http://127.0.0.1:{port}/calendar.ics?token=CANARY"))
            .await
            .unwrap_err();
        Err(error.into())
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
/// A failure's logged error never carries a URL's query: the canary token of a refused
/// connection stays out of the line.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failure_log_keeps_no_query_secret(pool: PgPool) {
    let lines = log_lines();
    let a = change(
        "https://cal.example.org/share?token=CANARY",
        "a",
        "/pub/app/tags/a",
    );
    batch(&pool, vec![a], Some("one")).await;
    let cfg = QueueConfig::default();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let _ = queue::run_job(&pool, &UnreachableResolver, &cfg, &job).await;
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let line = text
        .lines()
        .find(|l| l.contains("resolution failed") && l.contains(job.id.as_str()))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.contains("connect"), "{line}");
    assert!(!line.contains("CANARY"), "{line}");
}

/// A resolver whose page is too complex to parse.
struct TooComplexResolver;
#[async_trait::async_trait]
impl Resolver for TooComplexResolver {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, _: &str) -> anyhow::Result<ResourceMeta> {
        Err(pinakes_core::resolver::html::TooComplex {
            reason: "the CPU budget",
        }
        .into())
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
/// A resource whose refresh is too complex to parse loses its card: no title, no description,
/// status `error`, final with `too_complex`, and the change is recorded: the old card
/// does not stay.
#[sqlx::test(migrations = "../../migrations")]
async fn a_too_complex_refresh_clears_the_card(pool: PgPool) {
    let uri = "https://complex.example.org/page";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    let mut card = ResourceMeta::new(uri, "web", 3600);
    card.name = Some("Old title".into());
    card.description = Some("Old description".into());
    store::save_document(&pool, &id, 0, &card).await.unwrap();
    let changes_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM resource_change WHERE resource_id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 second' WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let cfg = QueueConfig::default();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(job.id, id);
    queue::run_job(&pool, &TooComplexResolver, &cfg, &job)
        .await
        .unwrap();
    let (status, last_error, is_final, name, doc): (
        String,
        Option<String>,
        bool,
        Option<String>,
        serde_json::Value,
    ) = sqlx::query_as("SELECT status,last_error,final,name,doc FROM resource WHERE id=$1")
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "error");
    assert_eq!(last_error.as_deref(), Some("too_complex"));
    assert!(is_final);
    assert_eq!(name, None);
    assert!(
        doc["name"].is_null() && doc["description"].is_null(),
        "{doc}"
    );
    let changes_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM resource_change WHERE resource_id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(changes_after, changes_before + 1);
    // The public card says so too.
    let app = pinakes_core::api::router(
        pinakes_core::api::AppState::new(pool.clone(), Default::default()).unwrap(),
    );
    let response = tower::ServiceExt::oneshot(
        app,
        axum::http::Request::get(format!("/v1/resources/{id}"))
            .extension(axum::extract::ConnectInfo(
                "127.0.0.9:1".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    let body = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(
        !text.contains("Old title") && !text.contains("Old description"),
        "{text}"
    );
}

/// A resolver whose error repeats what an upstream answered: two links in one span, the second
/// with user info, a query and a fragment, behind a 503.
struct UpstreamTextResolver;
#[async_trait::async_trait]
impl Resolver for UpstreamTextResolver {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, _: &str) -> anyhow::Result<ResourceMeta> {
        Err(anyhow::anyhow!(
            "failed [https://first.example/a,HTTPS://user:CANARY@second.example/b?t=CANARY#CANARY]"
        )
        .context(pinakes_core::resolver::Upstream(503)))
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
/// A failure's log line prints the failure's kind, the upstream status and the host, never the
/// error's text: nothing an upstream answered reaches the log, however it is shaped.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failure_log_prints_no_upstream_text(pool: PgPool) {
    let lines = log_lines();
    let a = change("https://site.example.org/page", "a", "/pub/app/tags/a");
    batch(&pool, vec![a], Some("one")).await;
    let cfg = QueueConfig::default();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let _ = queue::run_job(&pool, &UpstreamTextResolver, &cfg, &job).await;
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let line = text
        .lines()
        .find(|l| l.contains("resolution failed") && l.contains(job.id.as_str()))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.contains("\"host\":\"site.example.org\""), "{line}");
    assert!(line.contains("\"status\":\"503\""), "{line}");
    assert!(line.contains("\"kind\":\""), "{line}");
    assert!(
        !line.contains("CANARY") && !line.to_lowercase().contains("http"),
        "{line}"
    );
}

/// A hook that runs out of time is logged by the link's host, never the link: a canary token in
/// the query stays out of the line.
#[tokio::test]
async fn a_hook_timeout_names_no_link() {
    // The feed source's hook reads any host, so it is the one a passed deadline times out;
    // another hook answers a host it does not know at once. Nothing to log without it.
    if !needs_sources(&["feed"]) {
        return;
    }
    let lines = log_lines();
    // A resolver that never answers stands for the network: the hook is still waiting when the
    // deadline cuts it off, and no name is looked up for real.
    let egress = pinakes_core::resolver::egress::Egress::with_backends(
        Default::default(),
        std::sync::Arc::new(Unanswered),
        std::sync::Arc::new(Upstream {
            answers: Default::default(),
            asked: Default::default(),
        }),
    );
    // A deadline already passed: every wall hook times out at once.
    let uri = "https://hooks.example.org/page?token=CANARY";
    let _ =
        pinakes_core::sources::wall_hooks(&egress, uri, 3600, tokio::time::Instant::now()).await;
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let timed_out: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("wall hook timed out") && l.contains("hooks.example.org"))
        .collect();
    assert!(!timed_out.is_empty(), "{text}");
    assert!(!text.contains("CANARY"), "{text}");
}

/// A failed resolve is logged with its resource id, its URL's host and the kind of failure, the
/// class stored in `last_error`: the line can be found by site or by kind.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_resolve_is_logged_with_its_host_and_kind(pool: PgPool) {
    let lines = log_lines();
    let a = change(
        "https://flaky.example.org/page?token=x",
        "a",
        "/pub/app/tags/a",
    );
    batch(&pool, vec![a], Some("one")).await;
    let cfg = QueueConfig::default();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let _ = queue::run_job(&pool, &FailingResolver(503), &cfg, &job).await;
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let line: serde_json::Value = text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|l| {
            l["fields"]["message"] == "resolution failed"
                && l["fields"]["resource_id"] == job.id.as_str()
        })
        .unwrap_or_else(|| panic!("{text}"));
    assert_eq!(line["fields"]["resource_id"], job.id.as_str());
    assert_eq!(line["fields"]["host"], "flaky.example.org");
    assert_eq!(line["fields"]["kind"], "http_5xx");
    // Never the path or query.
    assert!(!text.contains("token=x"), "{text}");
}
#[sqlx::test(migrations = "../../migrations")]
async fn author_budgets_defer_without_counting_a_failure(pool: PgPool) {
    let a = change("https://example.org/one", "a", "/pub/app/tags/a");
    let b = change("https://example.org/two", "a", "/pub/app/tags/b");
    batch(&pool, vec![a, b], Some("one")).await;
    let cfg = QueueConfig::default();
    let budget = queue::AuthorBudget::default();
    let first = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let second = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert!(budget.admit(&pool, &first, 0.1).await.unwrap());
    assert!(!budget.admit(&pool, &second, 0.1).await.unwrap());
    let (leased, attempts): (bool, i32) =
        sqlx::query_as("SELECT lease_until IS NOT NULL,attempts FROM resource WHERE id=$1")
            .bind(&second.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!leased);
    assert_eq!(attempts, 0);
    assert!(queue::claim(&pool, "web", &cfg).await.unwrap().is_none());
    // Another public author can sponsor this same shared resource.
    let other = change(&second.uri, "b", "/pub/app/tags/c");
    batch(&pool, vec![other], Some("one")).await;
    assert!(budget.admit(&pool, &second, 0.1).await.unwrap());
}

/// One author's many new links do not hold up another author's: once the first author is over
/// budget, its other due links are given their turns at its rate, and the next claim is the
/// other author's link. A link both tagged, a lookup's place in the queue and the author's
/// `geo:` links (which no budget covers) are left alone.
#[sqlx::test(migrations = "../../migrations")]
async fn a_refused_author_s_links_wait_their_turn_behind_no_one_else_s(pool: PgPool) {
    let mut lines: Vec<Change> = (0..50)
        .map(|n| {
            change(
                &format!("https://flood.example.org/{n:02}"),
                "a",
                &format!("/pub/app/tags/{n:02}"),
            )
        })
        .collect();
    let shared = "https://flood.example.org/shared";
    lines.push(change(shared, "a", "/pub/app/tags/shared"));
    lines.push(change(shared, "b", "/pub/app/tags/shared-too"));
    lines.push(change("geo:46,8", "a", "/pub/app/tags/geo"));
    batch(&pool, lines, Some("one")).await;
    // The flood is due before the link both tagged, and that before the other author's own.
    sqlx::query("UPDATE resource SET next_attempt_at=now()-CASE WHEN uri=$1 THEN interval '30 seconds' ELSE interval '1 minute' END")
        .bind(shared)
        .execute(&pool)
        .await
        .unwrap();
    let other = "https://quiet.example.org/one";
    batch(
        &pool,
        vec![change(other, "b", "/pub/app/tags/quiet")],
        Some("one"),
    )
    .await;
    let cfg = QueueConfig::default();
    let budget = queue::AuthorBudget::default();
    let first = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let second = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert!(second.uri.starts_with("https://flood.example.org/"));
    // A lookup moved one of the flood's links to the front of the queue.
    let looked_up: String = sqlx::query_scalar(
        "UPDATE resource SET priority_at=now() WHERE id=(SELECT id FROM resource WHERE uri LIKE 'https://flood.example.org/__' AND lease_until IS NULL ORDER BY id LIMIT 1) RETURNING uri",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // One link in ten seconds for the author: the first runs, the second is refused.
    assert!(budget.admit(&pool, &first, 0.1).await.unwrap());
    assert!(!budget.admit(&pool, &second, 0.1).await.unwrap());
    // The next claims are the looked-up link and the links the other author can sponsor, not
    // the flood's third link.
    let mut next = vec![];
    while let Some(job) = queue::claim(&pool, "web", &cfg).await.unwrap() {
        next.push(job.uri);
    }
    assert_eq!(next, [looked_up.as_str(), shared, other]);
    let geo_due: bool =
        sqlx::query_scalar("SELECT next_attempt_at<=now() FROM resource WHERE uri LIKE 'geo:%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(geo_due, "a geo link is under no author budget");
    // The flood waits in the order it was due, ten seconds apart (the author's rate), no
    // attempt charged; the refused link is first again.
    let waits: Vec<(String, f64, i32)> = sqlx::query_as(
        "SELECT uri,extract(epoch FROM next_attempt_at-now())::float8,attempts FROM resource WHERE uri LIKE 'https://flood.example.org/__' AND lease_until IS NULL ORDER BY next_attempt_at,id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(waits.len(), 48);
    assert_eq!(waits[0].0, second.uri);
    for (turn, (uri, wait, attempts)) in waits.iter().enumerate() {
        let expected = 10.0 * (turn + 1) as f64;
        assert!((*wait - expected).abs() < 5.0, "{uri} turn {turn}: {wait}");
        assert_eq!(*attempts, 0, "{uri}");
    }
}

/// When an over-budget author's expedited link is refused, its other expedited links keep their
/// `priority_at` and take turns at the author's rate ahead of its plain links, while other
/// authors' plain due links and a normal author's lookup are claimed next.
#[sqlx::test(migrations = "../../migrations")]
async fn an_over_budget_author_s_expedited_links_wait_their_turn_in_order(pool: PgPool) {
    let mut lines: Vec<Change> = (0..50)
        .map(|n| {
            change(
                &format!("https://flood.example.org/e-{n:02}"),
                "a",
                &format!("/pub/app/tags/e-{n:02}"),
            )
        })
        .collect();
    for n in 0..10 {
        lines.push(change(
            &format!("https://flood.example.org/p-{n:02}"),
            "a",
            &format!("/pub/app/tags/p-{n:02}"),
        ));
    }
    let other = "https://quiet.example.org/one";
    lines.push(change(other, "b", "/pub/app/tags/quiet"));
    for n in 0..5 {
        lines.push(change(
            &format!("https://normal.example.org/p-{n:02}"),
            "c",
            &format!("/pub/app/tags/np-{n:02}"),
        ));
    }
    let normal_fast = "https://normal.example.org/fast";
    lines.push(change(normal_fast, "c", "/pub/app/tags/fast"));
    batch(&pool, lines, Some("one")).await;

    // Make `a`'s expedited links newer with `n` (`e-49` newest, `e-00` oldest) and `b`/`c`'s
    // plain links older than `a`'s plain links only by due time: `a` has an expedited backlog.
    sqlx::query(
        "UPDATE resource SET next_attempt_at=now()-interval '2 minutes', \
           priority_at=now()-(50-substring(uri from 'e-([0-9]+)$')::int)*interval '1 millisecond' \
         WHERE uri LIKE 'https://flood.example.org/e-%'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE resource SET next_attempt_at=now()-interval '1 minute' \
         WHERE uri LIKE 'https://flood.example.org/p-%'",
    )
    .execute(&pool)
    .await
    .unwrap();

    let cfg = QueueConfig::default();
    let budget = queue::AuthorBudget::default();
    let first = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(first.uri, "https://flood.example.org/e-49");
    let second = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(second.uri, "https://flood.example.org/e-48");

    assert!(budget.admit(&pool, &first, 0.1).await.unwrap());
    assert!(!budget.admit(&pool, &second, 0.1).await.unwrap());

    // Normal author `c` opens one link after `a`'s backlog is spread: it stays first.
    sqlx::query("UPDATE resource SET priority_at=now() WHERE uri=$1")
        .bind(normal_fast)
        .execute(&pool)
        .await
        .unwrap();

    let mut next = vec![];
    while let Some(job) = queue::claim(&pool, "web", &cfg).await.unwrap() {
        next.push(job.uri);
    }
    assert_eq!(next[0], normal_fast);
    assert!(next.contains(&other.to_owned()), "{next:?}");
    assert!(
        next.iter()
            .all(|u| !u.starts_with("https://flood.example.org/")),
        "none of the over-budget author's backlog stays due: {next:?}"
    );

    // Every waiting expedited link of `a` keeps `priority_at`, is ordered newest-first (`e-48`
    // down to `e-00`), and comes before `a`'s plain links.
    let waits: Vec<(String, bool, f64)> = sqlx::query_as(
        "SELECT uri,priority_at IS NOT NULL,extract(epoch FROM next_attempt_at-now())::float8 \
         FROM resource WHERE uri LIKE 'https://flood.example.org/%' AND lease_until IS NULL \
         ORDER BY next_attempt_at,id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(waits.len(), 59);
    assert_eq!(waits[0].0, second.uri);
    for (n, (uri, priority, wait)) in waits[..49].iter().enumerate() {
        let expect_uri = format!("https://flood.example.org/e-{:02}", 48 - n);
        assert_eq!(uri, &expect_uri, "turn {n}");
        assert!(*priority, "priority_at kept on {expect_uri}");
        let expected_wait = 10.0 * (n + 1) as f64;
        assert!(
            (*wait - expected_wait).abs() < 5.0,
            "{expect_uri} turn {n}: {wait}"
        );
    }
    for (uri, priority, _) in &waits[49..] {
        assert!(uri.starts_with("https://flood.example.org/p-"), "{uri}");
        assert!(!*priority, "{uri}");
    }
}

/// A refused derived link or alias's root, looked up or not, waits its own turn and moves no
/// other: the author's plain and looked-up links stay due.
#[sqlx::test(migrations = "../../migrations")]
async fn a_refused_derived_link_or_alias_root_moves_no_other_link(pool: PgPool) {
    let parent = "https://flood.example.org/calendar";
    let spelling = "https://flood.example.org/spelling";
    let plain = "https://flood.example.org/plain";
    let looked_up = "https://flood.example.org/looked-up";
    let lines = [parent, spelling, plain, looked_up]
        .iter()
        .enumerate()
        .map(|(n, uri)| change(uri, "a", &format!("/pub/app/tags/{n}")))
        .collect();
    batch(&pool, lines, Some("one")).await;
    let child = "https://flood.example.org/event";
    store::derive_resource(&pool, parent, child, "test", 10)
        .await
        .unwrap()
        .unwrap();
    let root = "https://flood.example.org/root";
    let root_id = store::ensure_resource(&pool, root).await.unwrap();
    sqlx::query("INSERT INTO resource_alias(alias_id,root_id,basis) SELECT id,$2,'canonical' FROM resource WHERE uri=$1")
        .bind(spelling)
        .bind(&root_id)
        .execute(&pool)
        .await
        .unwrap();
    let cfg = QueueConfig::default();
    let budget = queue::AuthorBudget::default();
    // Only the links of `$1` are due, `$2` of them looked up.
    let due = async |uris: &[&str], first: &[&str]| {
        sqlx::query("UPDATE resource SET lease_until=NULL,next_attempt_at=now()+CASE WHEN uri=ANY($1) THEN interval '-1 minute' ELSE interval '1 day' END,priority_at=CASE WHEN uri=ANY($2) THEN now() END")
            .bind(uris)
            .bind(first)
            .execute(&pool)
            .await
            .unwrap();
    };
    due(&[parent], &[]).await;
    let spent = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert!(budget.admit(&pool, &spent, 0.01).await.unwrap());
    for refused in [child, root] {
        for first in [&[looked_up][..], &[looked_up, refused][..]] {
            due(&[refused], &[]).await;
            let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
            assert_eq!(job.uri, refused);
            due(&[refused, plain, looked_up], first).await;
            assert!(!budget.admit(&pool, &job, 0.01).await.unwrap());
            let still_due: Vec<String> = sqlx::query_scalar(
                "SELECT uri FROM resource WHERE next_attempt_at<=now() ORDER BY uri",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(still_due, [looked_up, plain], "{refused} {first:?}");
        }
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn new_reference_reopens_final_pages_but_never_geo(pool: PgPool) {
    let page = change("https://example.org/final", "a", "/pub/app/tags/a");
    let geo = change("geo:46,8", "b", "/pub/app/tags/b");
    batch(&pool, vec![page.clone(), geo.clone()], Some("one")).await;
    sqlx::query("UPDATE resource SET final=true,resolved_at=now()-interval '1 day',next_attempt_at='infinity'")
        .execute(&pool)
        .await
        .unwrap();
    let mut page2 = page;
    page2.author = author("c");
    let mut geo2 = geo;
    geo2.author = author("d");
    batch(&pool, vec![page2, geo2], Some("one")).await;
    let final_geo: bool = sqlx::query_scalar("SELECT final FROM resource WHERE uri LIKE 'geo:%'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let final_page: bool =
        sqlx::query_scalar("SELECT final FROM resource WHERE uri LIKE 'https:%'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(final_geo);
    assert!(!final_page);
    // A new reference through an alias spelling (the link with a tracking parameter) reopens
    // the root, which holds the card; the alias row itself is never final.
    sqlx::query("UPDATE resource SET final=true,resolved_at=now()-interval '1 day',next_attempt_at='infinity' WHERE uri='https://example.org/final'")
        .execute(&pool)
        .await
        .unwrap();
    let spelling = change(
        "https://example.org/final?utm_source=feed",
        "e",
        "/pub/app/tags/e",
    );
    batch(&pool, vec![spelling], Some("one")).await;
    let (aliases, final_root): (i64, bool) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM resource_alias a WHERE a.root_id=r.id),r.final FROM resource r WHERE r.uri='https://example.org/final'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(aliases, 1);
    assert!(!final_root);
}

/// A dead letter comes back on a new reference to its link, as a final page reopens: due now,
/// with its failures forgotten. A repeat of a reference it already has, or a line from before the
/// link was stored (a replayed feed), revives nothing; neither does time alone.
#[sqlx::test(migrations = "../../migrations")]
async fn new_reference_revives_a_dead_letter_but_a_repeat_never_does(pool: PgPool) {
    let first = change("https://example.org/dead", "a", "/pub/app/tags/a");
    batch(&pool, vec![first.clone()], Some("one")).await;
    let dead = || {
        sqlx::query("UPDATE resource SET dead_letter=true,attempts=5,status='error',last_error='http',created_at=now()-interval '1 day',next_attempt_at=now()+interval '1 day'")
            .execute(&pool)
    };
    dead().await.unwrap();
    let state = || {
        sqlx::query_as::<_, (bool, i32, bool)>(
            "SELECT dead_letter,attempts,next_attempt_at<=now() FROM resource WHERE uri='https://example.org/dead'",
        )
        .fetch_one(&pool)
    };
    batch(&pool, vec![first.clone()], Some("one")).await;
    assert_eq!(state().await.unwrap(), (true, 5, false), "a repeat");
    let mut replayed = change("https://example.org/dead", "b", "/pub/app/tags/b");
    replayed.at = (Utc::now() - chrono::Duration::days(2)).timestamp_millis();
    batch(&pool, vec![replayed], Some("one")).await;
    assert_eq!(state().await.unwrap(), (true, 5, false), "an older line");
    let second = change("https://example.org/dead", "c", "/pub/app/tags/c");
    batch(&pool, vec![second], Some("one")).await;
    assert_eq!(state().await.unwrap(), (false, 0, true), "a new reference");
    // A dead letter that had a card is revived by a reference made after its last read.
    dead().await.unwrap();
    sqlx::query("UPDATE resource SET resolved_at=now()-interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    let third = change(
        "https://example.org/dead?utm_source=feed",
        "d",
        "/pub/app/tags/d",
    );
    batch(&pool, vec![third], Some("one")).await;
    assert_eq!(state().await.unwrap(), (false, 0, true), "through an alias");
}

/// A link never read is claimed before an overdue refresh, however long the refresh has waited;
/// an expedited row still comes first.
#[sqlx::test(migrations = "../../migrations")]
async fn a_new_link_is_claimed_before_an_overdue_refresh(pool: PgPool) {
    let (refresh, _) = store::ensure_resource_created(&pool, "https://example.org/refresh")
        .await
        .unwrap();
    let (new, _) = store::ensure_resource_created(&pool, "https://example.org/new")
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET status='ok',resolved_at=now()-interval '8 days',next_attempt_at=now()-interval '1 day' WHERE id=$1")
        .bind(&refresh)
        .execute(&pool)
        .await
        .unwrap();
    let cfg = QueueConfig::default();
    let claimed = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(claimed.id, new);
    let claimed = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(claimed.id, refresh);
    // An expedited refresh goes ahead of a new link.
    let (later, _) = store::ensure_resource_created(&pool, "https://example.org/later")
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET lease_until=NULL,priority_at=now() WHERE id=$1")
        .bind(&refresh)
        .execute(&pool)
        .await
        .unwrap();
    let claimed = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(claimed.id, refresh);
    let claimed = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(claimed.id, later);
}

/// A database that holds the cursor of another Nexus feed and none of the configured one is
/// refused, with the reset step and the other feed by host only. One the operator prepared, with
/// a cursor row for the configured feed (beside the old one, or the old one moved), starts,
/// under any spelling of its URL (a trailing `/`), and keeps that cursor.
#[sqlx::test(migrations = "../../migrations")]
async fn a_database_read_from_another_nexus_is_refused(pool: PgPool) {
    let configured = "http://nexus.example.org:8080";
    ingest::check_feed(&pool, configured).await.unwrap();
    let old = "https://user:SECRET@old.nexus.example.org/PRIVATEPATH?token=CANARY";
    sqlx::query("INSERT INTO feed_cursor(nexus,cursor) VALUES($1,7)")
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
    let error = ingest::check_feed(&pool, configured).await.unwrap_err();
    let text = format!("{error:#} {error:?}");
    assert!(text.contains("old.nexus.example.org"), "{text}");
    assert!(text.contains(ingest::CHANGING_NEXUS), "{text}");
    for secret in ["user", "SECRET", "PRIVATEPATH", "CANARY"] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
    // The operator gave the configured feed its row beside the old one: it starts.
    sqlx::query("INSERT INTO feed_cursor(nexus,cursor) VALUES($1,3)")
        .bind(configured)
        .execute(&pool)
        .await
        .unwrap();
    ingest::check_feed(&pool, configured).await.unwrap();
    assert_eq!(ingest::cursor(&pool, configured).await.unwrap().cursor, 3);
    // Or moved the old row to the new address (the same feed): it starts and reads on.
    sqlx::query("DELETE FROM feed_cursor WHERE nexus=$1")
        .bind(configured)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE feed_cursor SET nexus=$1")
        .bind(format!("{configured}/"))
        .execute(&pool)
        .await
        .unwrap();
    ingest::check_feed(&pool, configured).await.unwrap();
    assert_eq!(ingest::cursor(&pool, configured).await.unwrap().cursor, 7);
    ingest::check_feed(&pool, &format!("{configured}/"))
        .await
        .unwrap();
    // Another spelling's row beside the configured one's is the same feed: it is dropped.
    sqlx::query("INSERT INTO feed_cursor(nexus) VALUES($1)")
        .bind(format!("{configured}//"))
        .execute(&pool)
        .await
        .unwrap();
    ingest::check_feed(&pool, configured).await.unwrap();
    let rows: Vec<(String, i64)> = sqlx::query_as("SELECT nexus,cursor FROM feed_cursor")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(rows, [(configured.to_owned(), 7)]);
}

#[sqlx::test(migrations = "../../migrations")]
async fn epoch_replay_does_not_reopen_final_resource(pool: PgPool) {
    let old = change("https://example.org/finished", "a", "/pub/app/old");
    batch(&pool, vec![old.clone()], Some("before")).await;
    sqlx::query("UPDATE resource SET final=true,resolved_at=now(),next_attempt_at='infinity'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!batch(&pool, vec![old.clone()], Some("after")).await);
    batch(&pool, vec![old.clone()], Some("after")).await;
    assert!(sqlx::query_scalar::<_, bool>("SELECT final FROM resource")
        .fetch_one(&pool)
        .await
        .unwrap());
    let mut new = old;
    new.author = author("b");
    new.at = Utc::now().timestamp_millis() + 10;
    batch(&pool, vec![new], Some("after")).await;
    assert!(!sqlx::query_scalar::<_, bool>("SELECT final FROM resource")
        .fetch_one(&pool)
        .await
        .unwrap());
}

struct PanicOnce(std::sync::atomic::AtomicBool);
#[async_trait::async_trait]
impl Resolver for PanicOnce {
    fn name(&self) -> &'static str {
        "fixture"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        assert!(
            !self.0.swap(false, std::sync::atomic::Ordering::SeqCst),
            "hostile parser panic"
        );
        Ok(ResourceMeta::new(uri, "fixture", 3600))
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(3600)
    }
}
#[sqlx::test(migrations = "../../migrations")]
async fn resolver_panic_is_a_failed_job_and_next_batch_can_run(pool: PgPool) {
    let id = store::ensure_resource(&pool, "https://example.org/poison")
        .await
        .unwrap();
    let resolver = PanicOnce(std::sync::atomic::AtomicBool::new(true));
    // Claimed as a worker claims it, so the job holds a lease when its resolver panics.
    let job = queue::claim(&pool, "web", &QueueConfig::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.id, id);
    queue::run_batch(&pool, &resolver, &QueueConfig::default(), &[job])
        .await
        .unwrap();
    // The poisoned link is a failed job like any other: one attempt, its lease given back, due
    // again after the backoff, and no dead letter yet.
    let poisoned: (String, i32, bool, bool, bool) = sqlx::query_as(
        "SELECT status,attempts,lease_until IS NULL,dead_letter,next_attempt_at>now() FROM resource WHERE id=$1",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(poisoned, ("error".into(), 1, true, false, true));
    let id = store::ensure_resource(&pool, "https://example.org/healthy")
        .await
        .unwrap();
    let job = queue::Job {
        id: id.clone(),
        uri: "https://example.org/healthy".into(),
        generation: 0,
        attempts: 0,
    };
    queue::run_batch(&pool, &resolver, &QueueConfig::default(), &[job])
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM resource WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        "ok"
    );
}

struct FinishPanic;
#[sqlx::test(migrations = "../../migrations")]
async fn denials_expire_to_unreachable_backoff_and_recover(pool: PgPool) {
    let uri = "https://example.org/denied";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    let accepted = ResourceMeta::new(uri, "web", 3600);
    store::save_document(&pool, &id, 0, &accepted)
        .await
        .unwrap();
    let cfg = QueueConfig {
        max_failures: 1,
        ..Default::default()
    };
    let mut stale = None;
    for (kind, expired, expected) in [
        ("graphql", false, "ok"),
        ("upstream_denied", true, "unreachable"),
        ("graphql", true, "unreachable"),
    ] {
        sqlx::query("UPDATE resource SET next_attempt_at=now(),denied_since=CASE WHEN $2 THEN now()-interval '4 days' ELSE denied_since END WHERE id=$1")
            .bind(&id).bind(expired).execute(&pool).await.unwrap();
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        queue::run_job(&pool, &DeferredResolver(kind), &cfg, &job)
            .await
            .unwrap();
        if let Some(old) = &stale {
            queue::run_job(&pool, &DeferredResolver(kind), &cfg, old)
                .await
                .unwrap();
        }
        let state: (String, i32, bool, serde_json::Value) =
            sqlx::query_as("SELECT status,denial_streak,dead_letter,doc FROM resource WHERE id=$1")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state.0, expected);
        assert_eq!(
            state.1,
            if stale.is_none() {
                1
            } else if kind == "graphql" {
                3
            } else {
                2
            }
        );
        assert!(!state.2);
        assert_eq!(state.3["url"], uri);
        stale = Some(job);
    }
    store::save_document(&pool, &id, stale.unwrap().generation, &accepted)
        .await
        .unwrap();
    let state: (String, i32, bool) = sqlx::query_as(
        "SELECT status,denial_streak,denied_since IS NULL FROM resource WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, ("ok".into(), 0, true));
}
#[async_trait::async_trait]
impl Resolver for FinishPanic {
    fn name(&self) -> &'static str {
        "fixture"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        Ok(ResourceMeta::new(uri, "fixture", 3600))
    }
    fn refresh_after(&self, doc: &ResourceMeta) -> Duration {
        assert!(!doc.url.ends_with("/poison"), "completion panic");
        Duration::from_secs(3600)
    }
}
#[sqlx::test(migrations = "../../migrations")]
async fn finish_panic_fails_one_job_and_same_worker_finishes_rest(pool: PgPool) {
    let mut jobs = vec![];
    for path in ["poison", "healthy"] {
        let uri = format!("https://example.org/{path}");
        let id = store::ensure_resource(&pool, &uri).await.unwrap();
        jobs.push(queue::Job {
            id,
            uri,
            generation: 0,
            attempts: 0,
        });
    }
    queue::run_batch(&pool, &FinishPanic, &QueueConfig::default(), &jobs)
        .await
        .unwrap();
    let first: (String, i32, Option<String>) =
        sqlx::query_as("SELECT status,attempts,last_error FROM resource WHERE id=$1")
            .bind(&jobs[0].id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(first, ("error".into(), 1, Some("parse".into())));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT status FROM resource WHERE id=$1")
            .bind(&jobs[1].id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        "ok"
    );
    queue::run_job(&pool, &FinishPanic, &QueueConfig::default(), &jobs[0])
        .await
        .unwrap();
}

#[sqlx::test(migrations = "../../migrations")]
async fn invalid_non_event_feed_clock_has_its_own_rejection_reason(pool: PgPool) {
    let mut line = change(
        "https://example.org/clock",
        "fixture",
        "/pub/app/tags/clock",
    );
    line.at = i64::MAX;
    let metrics = pinakes_core::telemetry::Metrics::new().unwrap();
    let saved = ingest::cursor(&pool, "clock-fixture").await.unwrap();
    let page = FeedPage {
        page: pinakes_core::nexus::Changes {
            lines: vec![line],
            next_cursor: 1,
            skipped: Default::default(),
        },
        length: 1,
        epoch: Some("one".into()),
    };
    ingest::apply(
        &pool,
        "clock-fixture",
        &saved,
        &page,
        &Default::default(),
        &metrics,
    )
    .await
    .unwrap();
    assert_eq!(
        metrics
            .ingest_rejected
            .with_label_values(&["timestamp"])
            .get(),
        1
    );
    assert_eq!(
        metrics.ingest_rejected.with_label_values(&["event"]).get(),
        0
    );
    assert_eq!(
        ingest::cursor(&pool, "clock-fixture").await.unwrap().cursor,
        1
    );
}

/// Spotify's embedded-player links an older build stored as links of their own become aliases of
/// their track at `reextract` of the route each is stored on:
/// `open.spotify.com/embed/…` is on `media`, so `reextract web` folds only
/// `embed.spotify.com`, and `reextract web media` both.
#[sqlx::test(migrations = "../../migrations")]
async fn reextract_folds_a_stored_spotify_embed_on_its_own_route(pool: PgPool) {
    let track = "https://open.spotify.com/track/6LgJvl0Xdtc73RJ1mmpotq";
    let player = "https://open.spotify.com/embed/track/6LgJvl0Xdtc73RJ1mmpotq";
    let retired = "https://embed.spotify.com/?uri=spotify:track:6LgJvl0Xdtc73RJ1mmpotq";
    assert_eq!(pinakes_core::resolver::classify(player), Some("media"));
    assert_eq!(pinakes_core::resolver::classify(retired), Some("web"));
    let root = store::ensure_resource(&pool, track).await.unwrap();
    let mut ids = std::collections::BTreeMap::new();
    for uri in [player, retired] {
        ids.insert(uri, store::ensure_resource(&pool, uri).await.unwrap());
    }
    // As the older build left them: no alias, each on its route.
    sqlx::query("DELETE FROM resource_alias")
        .execute(&pool)
        .await
        .unwrap();
    for (uri, route) in [(player, "media"), (retired, "web")] {
        sqlx::query("UPDATE resource SET resolver=$2,status='ok' WHERE id=$1")
            .bind(&ids[uri])
            .bind(route)
            .execute(&pool)
            .await
            .unwrap();
    }
    let root_of = |uri: &str| {
        let (pool, id) = (pool.clone(), ids[uri].clone());
        async move {
            sqlx::query_scalar::<_, String>("SELECT root_id FROM resource_alias WHERE alias_id=$1")
                .bind(id)
                .fetch_optional(&pool)
                .await
                .unwrap()
        }
    };
    queue::reextract(&pool, &["web".into()]).await.unwrap();
    assert_eq!(root_of(retired).await, Some(root.clone()));
    assert_eq!(
        root_of(player).await,
        None,
        "`web` left the media route's embed"
    );
    queue::reextract(&pool, &["web".into(), "media".into()])
        .await
        .unwrap();
    assert_eq!(root_of(player).await, Some(root));
}

/// `pinakesd reextract <route…|all>` re-queues only the selected rows, now, fenced by a
/// generation bump, without their HTTP validators.
#[sqlx::test(migrations = "../../migrations")]
async fn reextract_requeues_the_selected_routes_without_validators(pool: PgPool) {
    let web = store::ensure_resource(&pool, "https://example.org/page")
        .await
        .unwrap();
    let geo = store::ensure_resource(&pool, "geo:46.0,8.9").await.unwrap();
    sqlx::query(
        "UPDATE resource SET status='ok',next_attempt_at=now()+interval '30 days',attempts=3",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO event_fetch(resource_id,validators) VALUES($1,'{\"etag\":\"x\"}')")
        .bind(&web)
        .execute(&pool)
        .await
        .unwrap();
    let state = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (bool, i32, i64)>(
                "SELECT next_attempt_at<=now(),attempts,generation FROM resource WHERE id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (_, _, before) = state(web.clone()).await;
    assert_eq!(queue::reextract(&pool, &["web".into()]).await.unwrap(), 1);
    assert_eq!(state(web.clone()).await, (true, 0, before + 1));
    assert!(!state(geo.clone()).await.0, "another route is left alone");
    let validators: serde_json::Value =
        sqlx::query_scalar("SELECT validators FROM event_fetch WHERE resource_id=$1")
            .bind(&web)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(validators, serde_json::json!({}));
    assert_eq!(queue::reextract(&pool, &["all".into()]).await.unwrap(), 2);
    assert!(queue::reextract(&pool, &[]).await.is_err());
}

/// Aliases an earlier build made outlive its rules until `reextract` checks them: a LinkedIn
/// `/posts/` link and a Reddit comment's permalink, once aliases of the activity and the post,
/// answer for themselves again and are re-queued, each with an `aliased` line naming itself; a
/// post spelling under a stale root moves to the post's root, and an alias the rules still make
/// stays. Each service's links are checked while its source is in the build. What `reextract`
/// does with any alias, whatever made it, is in
/// `reextract_releases_moves_and_keeps_aliases_by_the_rules_of_their_uris`.
#[sqlx::test(migrations = "../../migrations")]
async fn reextract_moves_or_releases_the_aliases_rules_no_longer_make(pool: PgPool) {
    let linkedin = has_sources(&["linkedin"]);
    let reddit = has_sources(&["reddit"]);
    if !linkedin && !reddit {
        return;
    }
    let post = "https://www.reddit.com/comments/1k3d0pk/";
    let stale = "https://example.org/stale-root";
    let posts = "https://www.linkedin.com/posts/linkedin_activity-7517918134654218241-7OWA";
    let activity = "https://www.linkedin.com/feed/update/urn:li:activity:7517918134654218241";
    let comment = "https://www.reddit.com/r/announcements/comments/1k3d0pk/a_title/abcdefg/";
    let spelling = "https://old.reddit.com/r/announcements/comments/1k3d0pk/a_title/";
    let short = "https://redd.it/1k3d0pk";
    let mut ids = std::collections::BTreeMap::new();
    for uri in [post, stale, posts, activity, comment, spelling, short] {
        ids.insert(uri, store::ensure_resource(&pool, uri).await.unwrap());
    }
    // As an earlier build left them: aliases without a route, their roots holding the cards.
    for (alias, root, basis, source) in [
        (posts, activity, "identifier", linkedin),
        (comment, post, "identifier", reddit),
        (spelling, stale, "identifier", reddit),
        (short, post, "identifier", reddit),
    ] {
        if !source {
            continue;
        }
        sqlx::query("INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,$3) ON CONFLICT(alias_id) DO UPDATE SET root_id=excluded.root_id,basis=excluded.basis")
            .bind(&ids[alias])
            .bind(&ids[root])
            .bind(basis)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE resource r SET resolver=NULL,status='ok',next_attempt_at=now()+interval '30 days' FROM resource_alias a WHERE a.alias_id=r.id")
        .execute(&pool)
        .await
        .unwrap();
    let root_of = |uri: &str| {
        let (pool, id) = (pool.clone(), ids[uri].clone());
        async move {
            sqlx::query_scalar::<_, String>("SELECT root_id FROM resource_alias WHERE alias_id=$1")
                .bind(id)
                .fetch_optional(&pool)
                .await
                .unwrap()
        }
    };
    // A route none of them is on leaves them all.
    queue::reextract(&pool, &["osm".into()]).await.unwrap();
    if linkedin {
        assert_eq!(root_of(posts).await, Some(ids[activity].clone()));
    }
    if reddit {
        assert_eq!(root_of(spelling).await, Some(ids[stale].clone()));
    }

    queue::reextract(&pool, &["all".into()]).await.unwrap();
    for (uri, source) in [(posts, linkedin), (comment, reddit)] {
        if !source {
            continue;
        }
        assert_eq!(root_of(uri).await, None, "{uri} answers for itself");
        let (resolver, due): (Option<String>, bool) =
            sqlx::query_as("SELECT resolver,next_attempt_at<=now() FROM resource WHERE id=$1")
                .bind(&ids[uri])
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(resolver.is_some() && due, "{uri} is re-queued on a route");
        let root: Option<String> = sqlx::query_scalar(
            "SELECT after->>'root' FROM resource_change WHERE resource_id=$1 AND class='aliased' ORDER BY seq DESC LIMIT 1",
        )
        .bind(&ids[uri])
        .fetch_optional(&pool)
        .await
        .unwrap()
        .flatten();
        assert_eq!(root.as_ref(), Some(&ids[uri]), "{uri}'s line names itself");
    }
    if reddit {
        assert_eq!(root_of(spelling).await, Some(ids[post].clone()));
        assert_eq!(root_of(short).await, Some(ids[post].clone()));
    }
}

/// What `reextract` does with an alias follows from the rules of its URI and the basis it was
/// made on, whatever source made it. One no rule names any more answers for itself again: it is
/// re-queued on its route with an `aliased` line naming itself, its reference counts for it and
/// no longer for its old root, and both regroup. One whose rule names another root moves there,
/// and the root it leaves is rescored. A page's own canonical, an official API's answer and an
/// alias the rules still make stay. A route none of them is on leaves them all.
#[sqlx::test(migrations = "../../migrations")]
async fn reextract_releases_moves_and_keeps_aliases_by_the_rules_of_their_uris(pool: PgPool) {
    // No rule of its URI names a root for it: an earlier build's alias, on another route's root.
    let own = "https://example.org/own-page";
    let old_root = "geo:46.0,8.9";
    // A tracking spelling under a root that is not its page.
    let tracked = "https://example.org/post?utm_source=share";
    let post = "https://example.org/post";
    let stale = "https://example.org/stale-root";
    // A tracking spelling under its page.
    let kept = "https://example.org/kept?utm_source=share";
    let kept_root = "https://example.org/kept";
    let page = "https://example.org/a/";
    let canonical = "https://example.org/a";
    // A link an official API named as another object's (no rule of its URI names that root).
    let named = "https://example.org/release/1";
    let record = "https://example.org/record/1";
    assert_eq!(pinakes_core::alias::root(own), None);
    assert_eq!(pinakes_core::resolver::classify(own), Some("web"));
    assert_eq!(pinakes_core::resolver::classify(old_root), Some("geo"));
    assert_eq!(
        pinakes_core::alias::root(tracked)
            .map(|a| a.root)
            .as_deref(),
        Some(post)
    );
    let mut ids = std::collections::BTreeMap::new();
    for uri in [
        own, old_root, tracked, post, stale, kept, kept_root, page, canonical, named, record,
    ] {
        ids.insert(uri, store::ensure_resource(&pool, uri).await.unwrap());
    }
    for (alias, root, basis) in [
        (own, old_root, "identifier"),
        (tracked, stale, "identifier"),
        (kept, kept_root, "tracking"),
        (page, canonical, "canonical"),
        (named, record, "source"),
    ] {
        sqlx::query("INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,$3) ON CONFLICT(alias_id) DO UPDATE SET root_id=excluded.root_id,basis=excluded.basis")
            .bind(&ids[alias])
            .bind(&ids[root])
            .bind(basis)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE resource r SET resolver=NULL,status='ok',next_attempt_at=now()+interval '30 days' FROM resource_alias a WHERE a.alias_id=r.id")
        .execute(&pool)
        .await
        .unwrap();
    // Each alias's one reference counts for its root, which holds the score.
    for (alias, root) in [(own, old_root), (tracked, stale)] {
        sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag','x',$3,now())")
            .bind(&ids[alias])
            .bind(author(alias))
            .bind(format!("/pub/app/tags/{}", ids[alias]))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO resource_score(resource_id,score,updated_at,newest_at) VALUES($1,1,now(),now())")
            .bind(&ids[root])
            .execute(&pool)
            .await
            .unwrap();
    }
    let root_of = |uri: &str| {
        let (pool, id) = (pool.clone(), ids[uri].clone());
        async move {
            sqlx::query_scalar::<_, String>("SELECT root_id FROM resource_alias WHERE alias_id=$1")
                .bind(id)
                .fetch_optional(&pool)
                .await
                .unwrap()
        }
    };
    let scored = |uri: &str| {
        let (pool, id) = (pool.clone(), ids[uri].clone());
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM resource_score WHERE resource_id=$1)",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let dirty = |uri: &str| {
        let (pool, id) = (pool.clone(), ids[uri].clone());
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM group_dirty WHERE resource_id=$1)",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    // A route none of them is on leaves them all.
    queue::reextract(&pool, &["osm".into()]).await.unwrap();
    assert_eq!(root_of(own).await, Some(ids[old_root].clone()));
    assert_eq!(root_of(tracked).await, Some(ids[stale].clone()));

    sqlx::query("DELETE FROM group_dirty")
        .execute(&pool)
        .await
        .unwrap();
    // The aliases' route. The released one's old root is on another, so `reextract` itself
    // writes nothing to that row.
    queue::reextract(&pool, &["web".into()]).await.unwrap();
    assert_eq!(root_of(own).await, None, "it answers for itself");
    let (resolver, due, status): (Option<String>, bool, String) =
        sqlx::query_as("SELECT resolver,next_attempt_at<=now(),status FROM resource WHERE id=$1")
            .bind(&ids[own])
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        (resolver.as_deref(), due, status.as_str()),
        (Some("web"), true, "ok"),
        "it is re-queued on its route"
    );
    let line: Option<String> = sqlx::query_scalar(
        "SELECT after->>'root' FROM resource_change WHERE resource_id=$1 AND class='aliased' ORDER BY seq DESC LIMIT 1",
    )
    .bind(&ids[own])
    .fetch_optional(&pool)
    .await
    .unwrap()
    .flatten();
    assert_eq!(line.as_ref(), Some(&ids[own]), "its line names itself");
    assert!(
        scored(own).await && !scored(old_root).await,
        "the released alias's reference counts for it, no longer for its old root"
    );
    assert!(
        dirty(own).await && dirty(old_root).await,
        "the released alias and its old root regroup"
    );
    // The spelling moved: its reference counts for its page, no longer for the stale root.
    assert_eq!(root_of(tracked).await, Some(ids[post].clone()));
    assert!(!scored(stale).await, "the old root is rescored");
    assert!(scored(post).await);
    assert_eq!(root_of(kept).await, Some(ids[kept_root].clone()));
    assert_eq!(root_of(page).await, Some(ids[canonical].clone()));
    assert_eq!(
        root_of(named).await,
        Some(ids[record].clone()),
        "an API's answer is no rule of the URI: it stays"
    );
}

/// A spelling whose rule names a link that is itself a stale alias moves to that link once it is
/// released, never to the link's old root, in one batch of `reextract` and across two (the
/// spelling's batch read first). Here, a page and its `?utm_source=` spelling were both aliases
/// of another page (`activity`), which no rule of the page's URI names.
#[sqlx::test(migrations = "../../migrations")]
async fn reextract_releases_a_link_before_moving_its_spellings(pool: PgPool) {
    let activity = "https://example.org/activity/first";
    let posts = "https://example.org/posts/first-activity";
    assert_eq!(pinakes_core::alias::root(posts), None);
    let id = |uri: &str| identity(uri).unwrap().0;
    let (activity_id, posts_id) = (id(activity), id(posts));
    // The first share spelling whose ID sorts before the link's.
    let spelling = (0u32..)
        .map(|n| format!("{posts}?utm_source=share{n}"))
        .find(|u| id(u) < posts_id)
        .unwrap();
    assert_eq!(
        pinakes_core::alias::root(&spelling)
            .map(|a| a.root)
            .as_deref(),
        Some(posts),
        "the spelling's rule names the link"
    );
    let spelling_id = id(&spelling);
    for uri in [activity, posts, spelling.as_str()] {
        store::ensure_resource(&pool, uri).await.unwrap();
    }
    let root_of = |alias: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT root_id FROM resource_alias WHERE alias_id=$1")
                .bind(alias)
                .fetch_optional(&pool)
                .await
                .unwrap()
        }
    };
    for batches in [1, 2] {
        if batches == 2 {
            // A thousand rows between the two IDs: the spelling's batch ends before the link.
            let low = u128::from_str_radix(&spelling_id, 16).unwrap();
            assert!(u128::from_str_radix(&posts_id, 16).unwrap() - low > 1000);
            let fillers: Vec<String> = (1..=1000u128)
                .map(|n| format!("{:032x}", low + n))
                .collect();
            sqlx::query("INSERT INTO resource(id,uri) SELECT f, 'https://example.org/filler/'||f FROM unnest($1::text[]) f")
                .bind(&fillers)
                .execute(&pool)
                .await
                .unwrap();
        }
        // As an earlier build left them: both aliases of the activity.
        for alias in [&posts_id, &spelling_id] {
            sqlx::query("INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,'identifier') ON CONFLICT(alias_id) DO UPDATE SET root_id=excluded.root_id,basis=excluded.basis")
                .bind(alias)
                .bind(&activity_id)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE resource SET resolver=NULL WHERE id=ANY($1)")
            .bind([&posts_id, &spelling_id])
            .execute(&pool)
            .await
            .unwrap();
        queue::reextract(&pool, &["all".into()]).await.unwrap();
        assert_eq!(root_of(posts_id.clone()).await, None, "{batches} batches");
        assert_eq!(
            root_of(spelling_id.clone()).await,
            Some(posts_id.clone()),
            "{batches} batches: the spelling follows the released link"
        );
    }
}

/// `pinakesd` holds the instance lock for its whole life, `reextract` included: no writer waits
/// on it, shared or exclusive, and a second daemon is refused.
#[sqlx::test(migrations = "../../migrations")]
async fn writers_never_wait_on_the_instance_lock(pool: PgPool) {
    let _instance = pinakes_core::locks::own_database(&pool).await.unwrap();
    let refused = pinakes_core::locks::own_database(&pool).await.unwrap_err();
    assert_eq!(
        refused.to_string(),
        "another pinakesd already owns this database"
    );
    let within = Duration::from_secs(10);
    let parent = "https://example.org/page";
    store::ensure_resource(&pool, parent).await.unwrap();
    // A derived link takes the write order shared, a re-extraction exclusive.
    let child = tokio::time::timeout(
        within,
        store::derive_resource(&pool, parent, "https://example.org/child", "test", 10),
    )
    .await
    .expect("a shared writer waited")
    .unwrap();
    assert!(child.is_some());
    let requeued = tokio::time::timeout(within, queue::reextract(&pool, &["all".into()]))
        .await
        .expect("a re-extraction waited")
        .unwrap();
    assert_eq!(requeued, 2);
}

/// A page promoted to the media or activitypub route by its own card keeps that route through
/// `reextract`, and is re-queued there; an ordinary page is re-classified.
#[sqlx::test(migrations = "../../migrations")]
async fn reextract_keeps_card_promoted_routes(pool: PgPool) {
    let promoted = store::ensure_resource(&pool, "https://video.example/watch/1")
        .await
        .unwrap();
    let plain = store::ensure_resource(&pool, "https://example.org/page")
        .await
        .unwrap();
    for (id, route) in [(&promoted, "media"), (&plain, "media")] {
        sqlx::query(
            "UPDATE resource SET resolver=$2,next_attempt_at=now()+interval '1 day' WHERE id=$1",
        )
        .bind(id)
        .bind(route)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE resource SET resolver='activitypub' WHERE id=$1")
        .bind(&plain)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(queue::reextract(&pool, &["all".into()]).await.unwrap(), 2);
    let routes: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT id,resolver,next_attempt_at<=now() FROM resource WHERE id=ANY($1) ORDER BY id",
    )
    .bind(vec![promoted.clone(), plain.clone()])
    .fetch_all(&pool)
    .await
    .unwrap();
    for (id, route, due) in routes {
        let expected = if id == promoted {
            "media"
        } else {
            "activitypub"
        };
        assert_eq!((route.as_str(), due), (expected, true), "{id}");
    }
}

/// An alias whose named root has become an alias meanwhile follows it to its own root (reads
/// follow one hop), and becoming an alias fences any job still running on the resource.
#[sqlx::test(migrations = "../../migrations")]
async fn aliases_never_chain_and_fence_running_jobs(pool: PgPool) {
    let first = store::ensure_resource(&pool, "https://example.org/a/")
        .await
        .unwrap();
    let generation = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT generation FROM resource WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let second = store::ensure_resource(&pool, "https://example.org/b")
        .await
        .unwrap();
    let before = generation(first.clone()).await;
    let mut tx = pool.begin().await.unwrap();
    let mut lines = vec![];
    for (id, root) in [
        (&first, "https://example.org/a"),
        // Named after its old root, which is an alias now.
        (&second, "https://example.org/a/"),
    ] {
        lines.extend(
            pinakes_core::alias::assign(
                &mut tx,
                id,
                &pinakes_core::alias::Alias {
                    root: root.into(),
                    basis: "canonical",
                },
            )
            .await
            .unwrap(),
        );
    }
    pinakes_core::alias::record(&mut tx, lines).await.unwrap();
    tx.commit().await.unwrap();
    let roots: Vec<(String, String)> =
        sqlx::query_as("SELECT alias_id,root_id FROM resource_alias ORDER BY alias_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let root = pinakes_core::model::identity("https://example.org/a")
        .unwrap()
        .0;
    assert!(roots.iter().all(|(_, r)| *r == root), "{roots:?}");
    // Each becoming an alias is one `aliased` line naming its root.
    let lines: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT resource_id,after->>'root' FROM resource_change WHERE class='aliased' ORDER BY seq",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        lines,
        vec![
            (first.clone(), Some(root.clone())),
            (second, Some(root.clone()))
        ]
    );
    assert_eq!(generation(first).await, before + 1);
}

/// An alias row is answered by its root and never fetched again, so it holds no failure: a
/// dead-lettered row that becomes an alias is `pending` with no error, a row read fine stays
/// `ok`, and `reextract` repairs an alias that still holds a failure. The admin counts leave
/// aliases out of the queue statuses and count them apart.
#[sqlx::test(migrations = "../../migrations")]
async fn an_alias_holds_no_failure_of_its_own(pool: PgPool) {
    let walled = store::ensure_resource(&pool, "https://example.org/walled-slug")
        .await
        .unwrap();
    let read = store::ensure_resource(&pool, "https://example.org/read-slug")
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET status='unreachable',last_error='wall',attempts=5,dead_letter=true,denial_streak=5,denied_since=now() WHERE id=$1")
        .bind(&walled)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE resource SET status='ok' WHERE id=$1")
        .bind(&read)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let mut lines = vec![];
    for (id, root) in [
        (&walled, "https://example.org/walled"),
        (&read, "https://example.org/read"),
    ] {
        lines.extend(
            pinakes_core::alias::assign(
                &mut tx,
                id,
                &pinakes_core::alias::Alias {
                    root: root.into(),
                    basis: "canonical",
                },
            )
            .await
            .unwrap(),
        );
    }
    pinakes_core::alias::record(&mut tx, lines).await.unwrap();
    tx.commit().await.unwrap();
    let state = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, Option<String>, i32, bool, i32)>(
                "SELECT status,last_error,attempts,dead_letter,denial_streak FROM resource WHERE id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        state(walled.clone()).await,
        ("pending".into(), None, 0, false, 0)
    );
    assert_eq!(state(read.clone()).await.0, "ok");
    // An alias that holds a failure (written as rows were before this rule) is repaired by
    // `reextract`.
    sqlx::query("UPDATE resource SET status='unreachable',last_error='wall',attempts=5,dead_letter=true WHERE id=$1")
        .bind(&walled)
        .execute(&pool)
        .await
        .unwrap();
    queue::reextract(&pool, &["web".into()]).await.unwrap();
    assert_eq!(
        state(walled.clone()).await,
        ("pending".into(), None, 0, false, 0)
    );
    // The admin counts: no queue status for the aliases, which are counted apart.
    sqlx::query("UPDATE resource SET status='unreachable',dead_letter=true WHERE id=$1")
        .bind(&walled)
        .execute(&pool)
        .await
        .unwrap();
    let app = pinakes_core::api::admin_router(
        pinakes_core::api::AppState::new(pool.clone(), pinakes_core::config::Config::default())
            .unwrap(),
    );
    let response = tower::ServiceExt::oneshot(
        app,
        axum::http::Request::get("/v1/info")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(info["counts"]["aliases"], 2, "{info}");
    let dead: i64 = info["resolvers"]["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["dead_letter"].as_i64())
        .sum();
    assert_eq!(dead, 0, "{info}");
}

/// The generation fence covers the alias a page's canonical makes: a job whose lease was taken
/// over writes no alias; the current job does.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stale_job_never_assigns_an_alias(pool: PgPool) {
    struct Canonical;
    #[async_trait::async_trait]
    impl pinakes_core::resolver::Resolver for Canonical {
        fn name(&self) -> &'static str {
            "web"
        }
        fn matches(&self, _: &str) -> bool {
            true
        }
        async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
            let mut d = ResourceMeta::new(uri, "web", 3600);
            d.name = Some("Page".into());
            d.alias_candidates = vec!["https://example.org/page".into()];
            Ok(d)
        }
        fn refresh_after(&self, _: &ResourceMeta) -> Duration {
            Duration::from_secs(3600)
        }
    }
    let uri = "https://example.org/page/";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    let generation = |pool: PgPool, id: String| async move {
        sqlx::query_scalar::<_, i64>("SELECT generation FROM resource WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let job = |generation| queue::Job {
        id: id.clone(),
        uri: uri.into(),
        attempts: 0,
        generation,
    };
    let stale = generation(pool.clone(), id.clone()).await;
    sqlx::query("UPDATE resource SET generation=generation+1 WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let aliased = |pool: PgPool, id: String| async move {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM resource_alias WHERE alias_id=$1)",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    queue::run_job(&pool, &Canonical, &Default::default(), &job(stale))
        .await
        .unwrap();
    assert!(!aliased(pool.clone(), id.clone()).await);
    queue::run_job(&pool, &Canonical, &Default::default(), &job(stale + 1))
        .await
        .unwrap();
    assert!(aliased(pool.clone(), id.clone()).await);
}

#[sqlx::test(migrations = "../../migrations")]
async fn our_own_rate_limit_is_its_own_class_and_no_failure(pool: PgPool) {
    let cfg = QueueConfig::default();
    let id = store::ensure_resource(&pool, "https://example.org/slow-host")
        .await
        .unwrap();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    queue::run_job(&pool, &DeferredResolver("rate_limited"), &cfg, &job)
        .await
        .unwrap();
    let (attempts, dead, error, delay): (i32, bool, String, f64) = sqlx::query_as(
        "SELECT attempts,dead_letter,last_error,extract(epoch FROM next_attempt_at-now())::float8 \
         FROM resource WHERE id=$1",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((attempts, dead, error.as_str()), (0, false, "rate_limited"));
    assert!(delay > 58.0 && delay <= 60.0, "{delay}");
}

/// A service that keeps answering 5xx, 408 or 429 (`RetryLater` of class `upstream`, `http_4xx`
/// or `http_5xx`): the link waits the named wait or the backoff, whichever is longer, the backoff
/// doubling while the class stays an upstream wait (one class to another keeps the streak). The
/// waits are no attempts and no dead letter: a link with no card shows `error` after
/// `max_failures` of them and is still read. Another outcome starts the streak over; a longer
/// named wait is never cut.
#[sqlx::test(migrations = "../../migrations")]
async fn upstream_waits_back_off_and_dead_letter(pool: PgPool) {
    struct Busy(&'static str, u64);
    #[async_trait::async_trait]
    impl Resolver for Busy {
        fn refresh_after(&self, _: &ResourceMeta) -> Duration {
            Duration::from_secs(60)
        }
        fn name(&self) -> &'static str {
            "web"
        }
        fn matches(&self, _: &str) -> bool {
            true
        }
        async fn resolve(&self, _: &str) -> anyhow::Result<ResourceMeta> {
            Err(pinakes_core::resolver::RetryLater {
                class: self.0,
                seconds: self.1,
            }
            .into())
        }
    }
    let cfg = QueueConfig {
        timeout_grace: 1,
        max_failures: 6,
        backoff_secs: 30,
        max_backoff_secs: 240,
        ..Default::default()
    };
    let id = store::ensure_resource(&pool, "https://example.org/slow-upstream")
        .await
        .unwrap();
    let mut rows = vec![];
    for answer in [
        Busy("upstream", 60),
        Busy("http_5xx", 60),
        Busy("http_4xx", 60),
        Busy("upstream", 60),
        // A named wait longer than the capped backoff stays whole.
        Busy("upstream", 7200),
        Busy("upstream", 60),
    ] {
        sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        queue::run_job(&pool, &answer, &cfg, &job).await.unwrap();
        let row: (i32, i32, bool, f64, String) = sqlx::query_as("SELECT timeout_streak,attempts,dead_letter,extract(epoch FROM next_attempt_at-now())::float8,status FROM resource WHERE id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        rows.push((row.0, row.1, row.2, row.3.round() as i64, row.4));
    }
    assert_eq!(
        rows,
        [
            (1, 0, false, 60, "pending".to_owned()),
            (2, 0, false, 60, "pending".to_owned()),
            (3, 0, false, 120, "pending".to_owned()),
            (4, 0, false, 240, "pending".to_owned()),
            (5, 0, false, 7200, "pending".to_owned()),
            (6, 0, false, 240, "error".to_owned()),
        ]
    );
    // The daemon's own waits (a host's budget, the operator's quota) charge nothing and keep the
    // streak; another outcome (here a timeout) starts it over.
    let mut rows = vec![];
    for answer in [
        DeferredResolver("rate_limited"),
        DeferredResolver("quota"),
        DeferredResolver("timeout"),
        DeferredResolver("upstream"),
    ] {
        sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        queue::run_job(&pool, &answer, &cfg, &job).await.unwrap();
        rows.push(
            sqlx::query_as::<_, (i32, i32, String)>(
                "SELECT timeout_streak,attempts,last_error FROM resource WHERE id=$1",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap(),
        );
    }
    assert_eq!(
        rows,
        [
            (6, 0, "upstream".to_owned()),
            (6, 0, "upstream".to_owned()),
            (1, 0, "timeout".to_owned()),
            (1, 0, "upstream".to_owned()),
        ]
    );
    // A PKARR relay outage is no answer about the link: no attempt, and the streak starts over.
    sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    queue::run_job(&pool, &DeferredResolver("relay_outage"), &cfg, &job)
        .await
        .unwrap();
    let row: (i32, i32, bool, String) = sqlx::query_as(
        "SELECT timeout_streak,attempts,dead_letter,last_error FROM resource WHERE id=$1",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, (0, 0, false, "relay_outage".to_owned()));
}

/// A short outage never dead-letters a link: at the default settings, an hour of 503s (several
/// waits, growing) leaves it to be read again, and it reads normally once the service answers.
/// Only failures that have lasted three days (the backoff of the streak's waits, counted from its
/// first) dead-letter it.
#[sqlx::test(migrations = "../../migrations")]
async fn an_upstream_outage_dead_letters_only_after_three_days(pool: PgPool) {
    let cfg = QueueConfig::default();
    let id = store::ensure_resource(&pool, "https://example.org/outage")
        .await
        .unwrap();
    let run = |resolver: &'static (dyn Resolver + Sync)| {
        let pool = pool.clone();
        let cfg = cfg.clone();
        let id = id.clone();
        async move {
            sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
                .bind(&id)
                .execute(&pool)
                .await
                .unwrap();
            let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
            queue::run_job(&pool, resolver, &cfg, &job).await.unwrap();
            sqlx::query_as::<_, (i32, i32, bool, f64, String)>("SELECT timeout_streak,attempts,dead_letter,extract(epoch FROM next_attempt_at-now())::float8,status FROM resource WHERE id=$1")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    static BUSY: DeferredResolver = DeferredResolver("http_5xx");
    let mut waited = 0.0;
    let mut waits = 0;
    while waited < 3600.0 {
        let (streak, attempts, dead, delay, _) = run(&BUSY).await;
        assert_eq!(
            (streak, attempts, dead),
            (waits + 1, 0, false),
            "after {waited} s"
        );
        waited += delay.round();
        waits += 1;
    }
    assert!(waits >= 5, "{waits} waits in an hour");
    static UP: FakeResolver = FakeResolver { fail: false };
    let (streak, attempts, dead, _, status) = run(&UP).await;
    assert_eq!(
        (streak, attempts, dead, status.as_str()),
        (0, 0, false, "ok")
    );
    // The waits of the defaults: 30 s doubling to an hour, so the 79th failure in a row comes
    // three days after the first (3810 s, then 71 waits of 3600 s); the 78th does not.
    assert!(queue::upstream_span(&cfg, 78) < 3 * 86400);
    assert!(queue::upstream_span(&cfg, 79) >= 3 * 86400);
    sqlx::query("UPDATE resource SET timeout_streak=77,last_error='http_5xx' WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let (streak, _, dead, delay, status) = run(&BUSY).await;
    assert_eq!(
        (streak, dead, status.as_str(), delay.round()),
        (78, false, "ok", 3600.0)
    );
    let (streak, attempts, dead, _, status) = run(&BUSY).await;
    assert_eq!(
        (streak, attempts, dead, status.as_str()),
        (79, 0, true, "error")
    );
}

fn too_large() -> anyhow::Error {
    pinakes_core::resolver::egress::BodyTooLarge { cap: 1024 }.into()
}
fn too_complex() -> anyhow::Error {
    pinakes_core::resolver::html::TooComplex {
        reason: "the CPU budget",
    }
    .into()
}
/// A web resolver whose fetch answers 200 (one observed fetch, as the worker counts it) and which
/// then gives each page in turn: a card, or an error.
struct FetchedResolver(Vec<fn(&str) -> anyhow::Result<ResourceMeta>>);
#[async_trait::async_trait]
impl Resolver for FetchedResolver {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, _: &str) -> anyhow::Result<ResourceMeta> {
        unreachable!("batched")
    }
    fn batch_size(&self) -> usize {
        self.0.len()
    }
    async fn resolve_batch(&self, uris: &[String]) -> Vec<anyhow::Result<ResourceMeta>> {
        let mut fetch = pinakes_core::telemetry::FetchGuard::start();
        fetch.status(200);
        drop(fetch);
        uris.iter()
            .zip(&self.0)
            .map(|(uri, page)| page(uri))
            .collect()
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
fn card(uri: &str) -> anyhow::Result<ResourceMeta> {
    let mut doc = ResourceMeta::new(uri, "web", 3600);
    doc.name = Some("A saved card".into());
    Ok(doc)
}
fn over_cap(_: &str) -> anyhow::Result<ResourceMeta> {
    Err(too_large())
}
fn complex(_: &str) -> anyhow::Result<ResourceMeta> {
    Err(too_complex())
}
/// Claims `uris` (due now) as one batch and runs it as a worker does: inside an observed fetch
/// scope.
async fn run_observed(
    pool: &PgPool,
    resolver: &FetchedResolver,
    uris: &[&str],
) -> (anyhow::Result<()>, Vec<queue::Job>) {
    for uri in uris {
        let id = store::ensure_resource(pool, uri).await.unwrap();
        sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 second' WHERE id=$1")
            .bind(&id)
            .execute(pool)
            .await
            .unwrap();
    }
    let cfg = QueueConfig::default();
    let mut jobs = queue::claim_sources(pool, &["web"], &cfg, uris.len())
        .await
        .unwrap();
    assert_eq!(jobs.len(), uris.len());
    // The resolver's pages go to the jobs in the order of `uris`.
    jobs.sort_by_key(|job| uris.iter().position(|uri| *uri == job.uri));
    let metrics = Metrics::new().unwrap();
    let (result, observations) = pinakes_core::telemetry::observe(
        &metrics,
        &resolver.manifest(),
        queue::run_batch(pool, resolver, &cfg, &jobs),
    )
    .await;
    assert_eq!(observations.len(), 1);
    (result, jobs)
}
async fn job_row(pool: &PgPool, uri: &str) -> (String, i32, bool, bool, Option<String>) {
    sqlx::query_as(
        "SELECT status,attempts,lease_until IS NULL,final,last_error FROM resource WHERE uri=$1",
    )
    .bind(uri)
    .fetch_one(pool)
    .await
    .unwrap()
}
async fn source_error(pool: &PgPool) -> Option<String> {
    sqlx::query_scalar("SELECT last_error FROM source_state WHERE source='web'")
        .fetch_one(pool)
        .await
        .unwrap()
}
/// A page over its size cap and a page too complex to parse finish their jobs like any failure:
/// the attempt counts (a too-complex page is final), the lease goes, and the source's health
/// records the class.
#[sqlx::test(migrations = "../../migrations")]
async fn a_page_over_its_cap_or_too_complex_finishes_its_job(pool: PgPool) {
    let uri = "https://over-cap.example.org/page";
    let (result, _) = run_observed(&pool, &FetchedResolver(vec![over_cap]), &[uri]).await;
    result.unwrap();
    assert_eq!(
        job_row(&pool, uri).await,
        ("error".into(), 1, true, false, Some("too_large".into()))
    );
    assert_eq!(source_error(&pool).await.as_deref(), Some("too_large"));

    let uri = "https://too-complex.example.org/page";
    let (result, _) = run_observed(&pool, &FetchedResolver(vec![complex]), &[uri]).await;
    result.unwrap();
    let (status, _, released, is_final, last_error) = job_row(&pool, uri).await;
    assert_eq!(
        (status.as_str(), released, is_final, last_error.as_deref()),
        ("error", true, true, Some("too_complex"))
    );
    assert_eq!(source_error(&pool).await.as_deref(), Some("too_complex"));
}
/// One page over its cap in a batch of three: the other two cards are saved, and no job keeps
/// its lease.
#[sqlx::test(migrations = "../../migrations")]
async fn a_page_over_its_cap_leaves_the_rest_of_its_batch_saved(pool: PgPool) {
    let uris = [
        "https://batch.example.org/first",
        "https://batch.example.org/over-cap",
        "https://batch.example.org/third",
    ];
    let resolver = FetchedResolver(vec![card, over_cap, card]);
    let (result, _) = run_observed(&pool, &resolver, &uris).await;
    result.unwrap();
    for uri in [uris[0], uris[2]] {
        let (status, attempts, released, _, _) = job_row(&pool, uri).await;
        assert_eq!(
            (status.as_str(), attempts, released),
            ("ok", 0, true),
            "{uri}"
        );
        let name: Option<String> = sqlx::query_scalar("SELECT name FROM resource WHERE uri=$1")
            .bind(uri)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(name.as_deref(), Some("A saved card"), "{uri}");
    }
    let (_, attempts, released, _, last_error) = job_row(&pool, uris[1]).await;
    assert_eq!(
        (attempts, released, last_error.as_deref()),
        (1, true, Some("too_large"))
    );
}
/// A source's health that cannot be written (here: every write of it refused) is logged by
/// source, class and host, and the batch's jobs still finish.
#[sqlx::test(migrations = "../../migrations")]
async fn unwritable_source_health_never_blocks_the_jobs(pool: PgPool) {
    let lines = log_lines();
    sqlx::query("CREATE FUNCTION refuse_health() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION 'DATABASE_ERROR_TEXT'; END$$")
        .execute(&pool)
        .await
        .unwrap();
    // Only the health columns: the change totals a saved card counts are not bookkeeping.
    sqlx::query("CREATE TRIGGER refuse_health BEFORE INSERT ON source_state FOR EACH ROW WHEN (NEW.last_success_at IS NOT NULL OR NEW.last_error IS NOT NULL) EXECUTE FUNCTION refuse_health()")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse_health_update BEFORE UPDATE OF last_success_at,last_error,consecutive_failures ON source_state FOR EACH ROW EXECUTE FUNCTION refuse_health()")
        .execute(&pool)
        .await
        .unwrap();
    let uris = [
        "https://health-refused.example.org/secret-path",
        "https://health-refused.example.org/over-cap",
    ];
    let resolver = FetchedResolver(vec![card, over_cap]);
    let (result, _) = run_observed(&pool, &resolver, &uris).await;
    result.unwrap();
    assert_eq!(job_row(&pool, uris[0]).await.0, "ok");
    let (_, attempts, released, _, _) = job_row(&pool, uris[1]).await;
    assert_eq!((attempts, released), (1, true));
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    let line = text
        .lines()
        .find(|l| {
            l.contains("source health not recorded") && l.contains("health-refused.example.org")
        })
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        line.contains("too_large") && line.contains("\"web\""),
        "{line}"
    );
    for secret in ["secret-path", "DATABASE_ERROR_TEXT"] {
        assert!(!line.contains(secret), "{line}");
    }
}
/// A batch whose first job cannot be finished still finishes the others, and reports the error.
#[sqlx::test(migrations = "../../migrations")]
async fn one_unfinishable_job_leaves_no_other_lease(pool: PgPool) {
    let uris = [
        "https://finish.example.org/refused",
        "https://finish.example.org/second",
        "https://finish.example.org/third",
    ];
    sqlx::query("CREATE FUNCTION refuse_finish() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION 'finish refused'; END$$")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse_finish BEFORE UPDATE ON resource FOR EACH ROW WHEN (OLD.uri='https://finish.example.org/refused' AND OLD.lease_until IS NOT NULL) EXECUTE FUNCTION refuse_finish()")
        .execute(&pool)
        .await
        .unwrap();
    let resolver = FetchedResolver(vec![card, card, card]);
    let (result, _) = run_observed(&pool, &resolver, &uris).await;
    assert!(result.is_err());
    for uri in [uris[1], uris[2]] {
        let (status, _, released, _, _) = job_row(&pool, uri).await;
        assert_eq!((status.as_str(), released), ("ok", true), "{uri}");
    }
}
/// A canary whose sample is too complex to parse records the failure and its own result.
#[sqlx::test(migrations = "../../migrations")]
async fn a_too_complex_canary_records_its_outcome(pool: PgPool) {
    use pinakes_core::{canary, config::CanaryConfig};
    struct Probe;
    #[async_trait::async_trait]
    impl Resolver for Probe {
        fn name(&self) -> &'static str {
            "web"
        }
        fn matches(&self, _: &str) -> bool {
            true
        }
        async fn resolve(&self, _: &str) -> anyhow::Result<ResourceMeta> {
            let mut fetch = pinakes_core::telemetry::FetchGuard::start();
            fetch.status(200);
            drop(fetch);
            Err(too_complex())
        }
        fn refresh_after(&self, _: &ResourceMeta) -> Duration {
            Duration::from_secs(86400)
        }
    }
    let mut manifest = pinakes_core::adapter::manifest("web");
    manifest.canary = Some("https://canary.example.org/sample".parse().unwrap());
    let config = CanaryConfig {
        enabled: true,
        ..Default::default()
    };
    let metrics = Metrics::new().unwrap();
    for refused in [false, true] {
        assert!(canary::claim(&pool, &manifest, &config)
            .await
            .unwrap()
            .is_none());
        sqlx::query(
            "UPDATE source_state SET canary_due_at=now(),last_error=NULL WHERE source='web'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let generation = canary::claim(&pool, &manifest, &config)
            .await
            .unwrap()
            .unwrap();
        if refused {
            sqlx::query("CREATE FUNCTION refuse_health() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION 'source health refused'; END$$")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("CREATE TRIGGER refuse_health BEFORE UPDATE OF last_error ON source_state FOR EACH ROW EXECUTE FUNCTION refuse_health()")
                .execute(&pool)
                .await
                .unwrap();
        }
        canary::run_manifest(&pool, &Probe, &manifest, &config, &metrics, generation)
            .await
            .unwrap();
        let (last_error, ok, leased): (Option<String>, Option<bool>, bool) = sqlx::query_as(
            "SELECT last_error,canary_ok,canary_lease_until IS NOT NULL FROM source_state WHERE source='web'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let want = (!refused).then_some("too_complex");
        assert_eq!(
            (last_error.as_deref(), ok, leased),
            (want, Some(false), false),
            "refused: {refused}"
        );
    }
}
/// Every source a running resolver reads has its fetch series from the start, at 0, not only the
/// five base routes: a rule on `increase()` reads its first drift, 429 or wall as a rise.
#[sqlx::test(migrations = "../../migrations")]
async fn every_running_resolver_s_sources_have_their_series_from_the_start(pool: PgPool) {
    use pinakes_core::resolver::egress::{Egress, Fetched, Transport};
    use std::sync::Arc;
    /// No request is made: the workers are stopped before they claim anything.
    struct NoNetwork;
    #[async_trait::async_trait]
    impl Transport for NoNetwork {
        async fn get(&self, _: &url::Url, _: &[std::net::SocketAddr]) -> anyhow::Result<Fetched> {
            anyhow::bail!("no network in this test")
        }
    }
    // The sources that have a `drift` series at 0.
    fn sources(metrics: &Metrics) -> std::collections::BTreeSet<String> {
        metrics
            .encode()
            .unwrap()
            .lines()
            .filter(|l| l.starts_with("pinakes_fetch_total{") && l.contains("outcome=\"drift\""))
            .filter(|l| l.ends_with(" 0"))
            .filter_map(|l| Some(l.split("source=\"").nth(1)?.split('"').next()?.to_owned()))
            .collect()
    }
    let metrics = Arc::new(Metrics::new().unwrap());
    let base = sources(&metrics);
    assert_eq!(base.len(), 5, "{base:?}");
    let mut config = pinakes_core::config::Config::default();
    config.pubky.enabled = false;
    config.canary.enabled = false;
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let mut workers = queue::spawn_with_egress(
        pool.clone(),
        config.clone(),
        Arc::new(tokio::sync::Notify::new()),
        shutdown,
        metrics.clone(),
        Egress::with_backends(
            config.egress.clone(),
            Arc::new(PublicDns),
            Arc::new(NoNetwork),
        ),
    )
    .unwrap();
    stop.send(true).unwrap();
    while workers.join_next().await.is_some() {}
    let all = sources(&metrics);
    assert!(all.is_superset(&base));
    assert!(all.len() > base.len(), "{all:?}");
}

/// A worker meets a page over its size cap: the job finishes with its attempt counted, the lease
/// goes at once (no fetch again after a lease), and the worker logs no persistence failure.
#[sqlx::test(migrations = "../../migrations")]
async fn a_worker_finishes_a_page_over_its_cap(pool: PgPool) {
    use pinakes_core::resolver::egress::{Egress, Fetched, Transport};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    struct OverCap(AtomicUsize);
    #[async_trait::async_trait]
    impl Transport for OverCap {
        async fn get(&self, _: &url::Url, _: &[std::net::SocketAddr]) -> anyhow::Result<Fetched> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(too_large())
        }
    }
    let lines = log_lines();
    let uri = "https://worker-over-cap.example.org/page";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 second' WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let mut config = pinakes_core::config::Config::default();
    config.pubky.enabled = false;
    config.event.enabled = false;
    config.canary.enabled = false;
    let transport = Arc::new(OverCap(AtomicUsize::new(0)));
    let egress = Egress::with_backends(
        config.egress.clone(),
        Arc::new(PublicDns),
        transport.clone(),
    );
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let mut workers = queue::spawn_with_egress(
        pool.clone(),
        config,
        Arc::new(tokio::sync::Notify::new()),
        shutdown,
        Arc::new(Metrics::new().unwrap()),
        egress,
    )
    .unwrap();
    let start = std::time::Instant::now();
    let row = loop {
        let row = job_row(&pool, uri).await;
        if row.1 > 0 || start.elapsed() > Duration::from_secs(30) {
            break row;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    stop.send(true).unwrap();
    while workers.join_next().await.is_some() {}
    assert_eq!(
        row,
        ("error".into(), 1, true, false, Some("too_large".into()))
    );
    assert_eq!(source_error(&pool).await.as_deref(), Some("too_large"));
    assert!(transport.0.load(Ordering::SeqCst) > 0);
    let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
    assert!(!text.contains("queue persistence failed"), "{text}");
}

/// The `pending` gauge counts rows by the claim's own condition. A derived
/// link whose derivation has ended and that nobody references is never claimed: it is not
/// pending while it waits for its cleanup, and is again once someone references it.
#[sqlx::test(migrations = "../../migrations")]
async fn a_derived_link_nothing_keeps_is_not_pending(pool: PgPool) {
    async fn pending(pool: &PgPool) -> i64 {
        // A registry of its own each time: a registry reads the database once in 15 seconds.
        let metrics = Metrics::new().unwrap();
        metrics.refresh(pool).await.unwrap();
        let text = metrics.encode().unwrap();
        text.lines()
            .find_map(|l| {
                l.strip_prefix("pinakes_queue_depth{resolver=\"web\",state=\"pending\"} ")
            })
            .unwrap_or_else(|| panic!("no pending series for web:\n{text}"))
            .parse()
            .unwrap()
    }
    let parent = "https://pending.example.org/calendar";
    let child = "https://pending.example.org/event";
    let parent_id = store::ensure_resource(&pool, parent).await.unwrap();
    let child_id = store::derive_resource(&pool, parent, child, "test", 10)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(pending(&pool).await, 2);
    sqlx::query(
        "UPDATE resource_derivation SET expires_at=now()-interval '1 hour' WHERE child_id=$1",
    )
    .bind(&child_id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(pending(&pool).await, 1, "the ended derived link is counted");
    // Someone references it: it is work again.
    assert!(
        batch(
            &pool,
            vec![change(child, "reader", "/pub/app/tags/1")],
            None
        )
        .await
    );
    assert_eq!(pending(&pool).await, 2);
    sqlx::query("DELETE FROM reference")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(pending(&pool).await, 1);
    // The claim takes the same rows.
    let jobs = queue::claim_batch(&pool, "web", &QueueConfig::default(), 10)
        .await
        .unwrap();
    assert_eq!(
        jobs.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(),
        [parent_id.as_str()]
    );
    assert_eq!(pending(&pool).await, 0);
}

/// A batch's lease outlives the batch's deadline (`RESOLVE_TIMEOUT` a link): a claim of fifty
/// links leases each for 15 s a link and 10 s more (760 s), though `lease_secs` is 60; a link
/// claimed alone is leased `lease_secs`.
#[sqlx::test(migrations = "../../migrations")]
async fn a_batch_claim_is_leased_for_the_whole_batch(pool: PgPool) {
    for n in 0..50 {
        store::ensure_resource(&pool, &format!("https://lease.example.org/{n:02}"))
            .await
            .unwrap();
    }
    let cfg = QueueConfig::default();
    assert_eq!(cfg.lease_secs, 60);
    let jobs = queue::claim_batch(&pool, "web", &cfg, 50).await.unwrap();
    assert_eq!(jobs.len(), 50);
    let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
    let lease = |ids: Vec<String>| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (f64, f64)>(
                "SELECT min(extract(epoch FROM lease_until-now()))::float8,max(extract(epoch FROM lease_until-now()))::float8 FROM resource WHERE id=ANY($1)",
            )
            .bind(ids)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (shortest, longest) = lease(ids.iter().map(|s| s.to_string()).collect()).await;
    let deadline = pinakes_core::resolver::RESOLVE_TIMEOUT.as_secs_f64() * 50.0;
    assert_eq!(deadline, 750.0);
    assert!(
        shortest > deadline && longest <= deadline + 10.0,
        "{shortest} {longest}"
    );
    store::ensure_resource(&pool, "https://lease.example.org/alone")
        .await
        .unwrap();
    let alone = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let (shortest, longest) = lease(vec![alone.id]).await;
    assert!(shortest > 55.0 && longest <= 60.0, "{shortest} {longest}");
}

/// A page that says what it is called, with no service of its own.
struct Says(Status);
#[async_trait::async_trait]
impl Resolver for Says {
    fn name(&self) -> &'static str {
        "web"
    }
    fn matches(&self, _: &str) -> bool {
        true
    }
    async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
        let mut doc = ResourceMeta::new(uri, "web", 86400);
        doc.name = Some("Douglas Adams".into());
        doc.site = "A page's own name".into();
        doc.service = None;
        doc.status = self.0.clone();
        Ok(doc)
    }
    fn refresh_after(&self, _: &ResourceMeta) -> Duration {
        Duration::from_secs(86400)
    }
}
/// A card read from a service the lookups know is named after the service and takes its
/// service, whatever its page says; a card found gone keeps what it had.
#[sqlx::test(migrations = "../../migrations")]
async fn a_service_card_is_named_after_its_service(pool: PgPool) {
    let cfg = QueueConfig::default();
    for (uri, status, site, service) in [
        (
            "https://www.wikidata.org/wiki/Q42",
            Status::Ok,
            "Wikidata",
            Some("Wikidata"),
        ),
        (
            "https://www.wikidata.org/wiki/Q5",
            Status::Missing,
            "A page's own name",
            None,
        ),
    ] {
        assert_eq!(pinakes_core::lookups::service_name(uri), Some("Wikidata"));
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let route: Option<String> = sqlx::query_scalar("SELECT resolver FROM resource WHERE id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let route = route.expect("a routed link");
        // A missing answer is saved once a second read confirms it.
        let reads = if status == Status::Missing { 2 } else { 1 };
        for _ in 0..reads {
            tokio::time::sleep(Duration::from_millis(2)).await;
            sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
                .bind(&id)
                .execute(&pool)
                .await
                .unwrap();
            let job = queue::claim(&pool, &route, &cfg).await.unwrap().unwrap();
            assert_eq!(job.id, id);
            queue::run_job(&pool, &Says(status.clone()), &cfg, &job)
                .await
                .unwrap();
        }
        let stored: (String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT status,doc->>'site',doc->>'service' FROM resource WHERE id=$1")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            stored,
            (
                status.as_str().into(),
                Some(site.into()),
                service.map(Into::into)
            ),
            "{uri}"
        );
    }
}

/// A refusal is fenced by its claim's generation: a worker whose lease ran out, and whose link
/// another worker has claimed since, puts nothing off; the new claim keeps its lease. A refusal
/// of the current claim puts the link off.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stale_refusal_puts_nothing_off(pool: PgPool) {
    let a = change("https://example.org/one", "a", "/pub/app/tags/a");
    let b = change("https://example.org/two", "a", "/pub/app/tags/b");
    batch(&pool, vec![a, b], Some("one")).await;
    let cfg = QueueConfig::default();
    let budget = queue::AuthorBudget::default();
    let first = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    let stale = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert!(budget.admit(&pool, &first, 0.1).await.unwrap());
    sqlx::query("UPDATE resource SET lease_until=now()-interval '1 second' WHERE id=$1")
        .bind(&stale.id)
        .execute(&pool)
        .await
        .unwrap();
    let current = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(
        (current.id.as_str(), current.generation),
        (stale.id.as_str(), stale.generation + 1)
    );
    // Whether a lease holds the link, its generation, and whether it is due.
    let held = || {
        let (pool, id) = (pool.clone(), current.id.clone());
        async move {
            sqlx::query_as::<_, (bool, i64, bool)>(
                "SELECT coalesce(lease_until>now(),false),generation,next_attempt_at<=now() FROM resource WHERE id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert!(!budget.admit(&pool, &stale, 0.1).await.unwrap());
    assert_eq!(
        held().await,
        (true, current.generation, true),
        "the stale refusal moved nothing"
    );
    assert!(!budget.admit(&pool, &current, 0.1).await.unwrap());
    assert_eq!(
        held().await,
        (false, current.generation, false),
        "the current refusal puts it off"
    );
}

/// A card an official API names as another link's root keeps that link as its alias when the
/// card is found gone: only a feed item that has left its feed lets go of its pages.
#[sqlx::test(migrations = "../../migrations")]
async fn a_root_found_gone_keeps_its_source_aliases(pool: PgPool) {
    /// An API that names each filing's filer as its root, and finds the filer gone.
    struct Filings {
        root: String,
    }
    #[async_trait::async_trait]
    impl Resolver for Filings {
        fn name(&self) -> &'static str {
            "web"
        }
        fn matches(&self, _: &str) -> bool {
            true
        }
        async fn resolve(&self, uri: &str) -> anyhow::Result<ResourceMeta> {
            let mut doc = ResourceMeta::new(uri, "web", 86400);
            if uri == self.root {
                doc.status = Status::Missing;
            } else {
                doc.name = Some("A filing".into());
                doc.source_root = Some(self.root.clone());
            }
            Ok(doc)
        }
        fn refresh_after(&self, _: &ResourceMeta) -> Duration {
            Duration::from_secs(86400)
        }
    }
    let cfg = QueueConfig::default();
    let filings = Filings {
        root: "https://filings.example.org/filer/1".into(),
    };
    let filing = store::ensure_resource(&pool, "https://filings.example.org/filing/1")
        .await
        .unwrap();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(job.id, filing);
    queue::run_job(&pool, &filings, &cfg, &job).await.unwrap();
    let (root, _, _) = identity(&filings.root).unwrap();
    let alias = || {
        let (pool, filing) = (pool.clone(), filing.clone());
        async move {
            sqlx::query_as::<_, (String, String)>(
                "SELECT root_id,basis FROM resource_alias WHERE alias_id=$1",
            )
            .bind(filing)
            .fetch_optional(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(alias().await, Some((root.clone(), "source".into())));
    // The filer is read twice and found gone.
    for _ in 0..2 {
        tokio::time::sleep(Duration::from_millis(2)).await;
        sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
            .bind(&root)
            .execute(&pool)
            .await
            .unwrap();
        let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
        assert_eq!(job.id, root);
        queue::run_job(&pool, &filings, &cfg, &job).await.unwrap();
    }
    let status: String = sqlx::query_scalar("SELECT status FROM resource WHERE id=$1")
        .bind(&root)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "missing");
    assert_eq!(
        alias().await,
        Some((root, "source".into())),
        "the filing stays its alias"
    );
}

/// A claim never waits for a row another claim is taking (its row lock): it takes the next due
/// row at once, and the held row once it is let go.
#[sqlx::test(migrations = "../../migrations")]
async fn a_claim_passes_over_a_row_another_claim_holds(pool: PgPool) {
    let held = store::ensure_resource(&pool, "https://example.org/held")
        .await
        .unwrap();
    let free = store::ensure_resource(&pool, "https://example.org/free")
        .await
        .unwrap();
    // The held row is first in the claim's order.
    sqlx::query("UPDATE resource SET next_attempt_at=now()-interval '1 minute' WHERE id=$1")
        .bind(&held)
        .execute(&pool)
        .await
        .unwrap();
    let mut other = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM resource WHERE id=$1 FOR UPDATE")
        .bind(&held)
        .execute(&mut *other)
        .await
        .unwrap();
    let cfg = QueueConfig::default();
    let job = tokio::time::timeout(Duration::from_secs(10), queue::claim(&pool, "web", &cfg))
        .await
        .expect("the claim waited for a row another claim holds")
        .unwrap()
        .unwrap();
    assert_eq!(job.id, free);
    other.rollback().await.unwrap();
    let job = queue::claim(&pool, "web", &cfg).await.unwrap().unwrap();
    assert_eq!(job.id, held);
}
