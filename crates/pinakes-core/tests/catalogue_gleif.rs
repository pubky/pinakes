//! The GLEIF importer through the daemon's own runner (`catalogue::run`) over a fresh database,
//! reading recorded real records (`tests/fixtures/catalogue/gleif`): from a local directory and
//! from a local server that answers as GLEIF's APIs and serves the files zipped. The first
//! import (cards, keys, facts, identifiers, relationships), an update from delta files that
//! writes only what changed and carries over what a delta does not hold, the joins of shared
//! links, and a broken archive refused once.
use pinakes_core::{
    catalogue::{
        gleif, join,
        run::{self, Context, Pace, Run},
        store, Catalogue,
    },
    config::Config,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{
    collections::HashMap,
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/catalogue/gleif/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}
/// A ZIP64 archive of one deflated file, as GLEIF writes its files: the CRC-32 in the local
/// header, both sizes `0xFFFFFFFF` there and in its ZIP64 field, the central directory after the
/// data.
fn zipped(name: &str, data: &[u8]) -> Vec<u8> {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    let mut e = flate2::write::DeflateEncoder::new(vec![], flate2::Compression::fast());
    e.write_all(data).unwrap();
    let compressed = e.finish().unwrap();
    let mut out = vec![];
    out.extend(0x0403_4b50u32.to_le_bytes());
    out.extend(45u16.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(8u16.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend(crc.sum().to_le_bytes());
    out.extend([0xFFu8; 8]);
    out.extend((name.len() as u16).to_le_bytes());
    out.extend(20u16.to_le_bytes());
    out.extend(name.as_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend((data.len() as u64).to_le_bytes());
    out.extend((compressed.len() as u64).to_le_bytes());
    out.extend(compressed);
    out.extend(b"PK\x01\x02");
    out
}
fn context(pool: &PgPool, dir: &Path) -> Context {
    let mut config = Config::default();
    config.catalogues.dir = dir.to_string_lossy().into_owned();
    config.egress.contact = "test@example.org".into();
    let mut ctx = Context::new(pool.clone(), Arc::new(config));
    ctx.free_disk = Arc::new(|_| Ok(u64::MAX));
    ctx.pace = Pace {
        retry: Duration::from_millis(20),
        disk: Duration::from_millis(20),
        turn: Duration::from_millis(20),
        lock_check: Duration::from_millis(200),
    };
    ctx
}
/// Each card's source ID with its row version: unchanged only when the row was not written.
async fn versions(pool: &PgPool) -> HashMap<String, String> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT source_id,xmin::text||'/'||xmax::text FROM catalogue_card WHERE catalogue='gleif'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}
/// A stored card: its link, name, keys, details with its identifiers (`ids`) beside them under
/// `ids` (details themselves hold none), and fame.
async fn card(pool: &PgPool, lei: &str) -> Option<(String, String, Vec<String>, Value, f32)> {
    sqlx::query_as(
        "SELECT uri,name,keys,CASE WHEN details ? 'ids' THEN details ELSE details || jsonb_build_object('ids', ids) END,fame FROM catalogue_card WHERE catalogue='gleif' AND source_id=$1",
    )
    .bind(lei)
    .fetch_optional(pool)
    .await
    .unwrap()
}
/// A directory of the fixture files under the names `--from DIR` reads.
fn dir_of(root: &Path, name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for (from, to) in files {
        std::fs::write(dir.join(to), fixture(from)).unwrap();
    }
    dir
}

const CREDIT_AGRICOLE: &str = "1VUV7VQFKUOQSJ21A208";
const DEKA: &str = "0W2PZJM8XOY22M4GG883";
const QUEST: &str = "0292002717G4T0CH6E65";
const FBN: &str = "029200370B2O2ZA1C754";

#[sqlx::test(migrations = "../../migrations")]
async fn gleif_imports_and_updates_from_delta_files(pool: PgPool) {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(&pool, root.path());
    let full = dir_of(
        root.path(),
        "full",
        &[
            ("lei2.csv", "lei2.csv"),
            ("rr.csv", "rr.csv"),
            ("bic.csv", "bic.csv"),
            ("isin.csv", "isin.csv"),
            ("mic.csv", "mic.csv"),
            ("oc.csv", "oc.csv"),
            ("qcc.csv", "qcc.csv"),
        ],
    );
    let importer =
        Arc::new(gleif::Gleif::new(gleif::Source::Dir(full), "test@example.org").unwrap());
    run::run_once(importer, &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    // Ten records: a duplicate and an annulled one are no cards.
    let all = versions(&pool).await;
    assert_eq!(all.len(), 8, "{all:?}");
    assert!(!all.contains_key("029200098C3K8BI2D551") && !all.contains_key("0292001629A3Q7XJ0D13"));

    let (uri, name, keys, details, fame) = card(&pool, CREDIT_AGRICOLE).await.unwrap();
    // The gleif source's root: a shared gleif.org link and the card are one.
    if pinakes_core::test_support::has_sources(&["gleif"]) {
        assert_eq!(uri, format!("lei:{CREDIT_AGRICOLE}"));
    }
    assert_eq!(name, "CREDIT AGRICOLE CORPORATE AND INVESTMENT BANK");
    assert!(keys.contains(&format!("lei:{CREDIT_AGRICOLE}")), "{keys:?}");
    let facts = &details["card"]["facts"];
    assert_eq!(facts["lei"], CREDIT_AGRICOLE);
    assert_eq!(facts["jurisdiction"], "FR");
    assert_eq!(facts["registration_status"], "ISSUED");
    assert_eq!(facts["registered_at"], "RA000189");
    assert_eq!(facts["registered_as"], "304187701");
    assert!(facts["bic"].as_str().unwrap().contains("; "), "{facts}");
    assert_eq!(details["card"]["site"], "GLEIF");
    assert_eq!(details["card"]["address"]["country_code"], "fr");
    // Every identifier GLEIF gives: the register's, the mapping files' (ISINs capped, counted).
    let ids = &details["ids"];
    assert_eq!(ids["registration_authority_id"], json!(["RA000189"]));
    assert_eq!(ids["bic"].as_array().unwrap().len(), 18);
    assert_eq!(
        ids["isin"].as_array().unwrap().len(),
        pinakes_core::catalogue::ID_VALUES_CAP
    );
    // They are the card's `ids`, no longer part of its details.
    let in_details: bool = sqlx::query_scalar(
        "SELECT bool_or(details ? 'ids') FROM catalogue_card WHERE catalogue='gleif'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!in_details);
    assert_eq!(details["isin_count"], 120);
    assert_eq!(ids["mic"].as_array().unwrap().len(), 2);
    assert_eq!(ids["opencorporates_id"], json!(["fr/304187701"]));
    assert_eq!(ids["qcc"], json!(["QFRG3716XS"]));
    assert_eq!(ids["mic"], json!(["AACA", "UKCA"]));
    assert_eq!(
        details["relations"]["IS_DIRECTLY_CONSOLIDATED_BY"],
        json!(["969500TJ5KRTCJQWXH05"])
    );
    // A listed bank ranks above an entity with no such identifier.
    let (_, _, _, quest_details, quest_fame) = card(&pool, QUEST).await.unwrap();
    assert!(fame > quest_fame, "{fame} {quest_fame}");
    assert_eq!(
        quest_details["relations"]["IS_ULTIMATELY_CONSOLIDATED_BY"],
        json!([FBN])
    );
    // A lapsed registration is still a card, ranked lower.
    let (_, _, _, lapsed, _) = card(&pool, "001GPB6A9XPE8XJICC14").await.unwrap();
    assert_eq!(lapsed["card"]["facts"]["registration_status"], "LAPSED");

    // The update: one record renamed, one annulled, one new entity; one relationship ended (its
    // child's record unchanged) and a fund manager added to the renamed one.
    let before = versions(&pool).await;
    let delta = dir_of(
        root.path(),
        "delta",
        &[("lei2-delta.csv", "lei2.csv"), ("rr-delta.csv", "rr.csv")],
    );
    let importer =
        Arc::new(gleif::Gleif::new(gleif::Source::Dir(delta), "test@example.org").unwrap());
    let (_, written) = run::run_once(importer.clone(), &ctx, Run::Update, |_| {})
        .await
        .unwrap();
    assert_eq!(
        (written.inserted, written.changed, written.removed),
        (1, 2, 1),
        "{written:?}"
    );
    let after = versions(&pool).await;
    for (id, version) in &before {
        if ![CREDIT_AGRICOLE, DEKA, QUEST].contains(&id.as_str()) {
            assert_eq!(after.get(id), Some(version), "{id} rewritten");
        }
    }
    assert!(!after.contains_key(DEKA), "annulled: its card goes");
    assert!(after.contains_key("010CMKZ3VON21WF2ZD45"));
    // The renamed one keeps what the delta does not hold: its mapped identifiers and the
    // relationship types the delta does not name; it gains the one the delta adds.
    let (_, name, _, details, fame_after) = card(&pool, CREDIT_AGRICOLE).await.unwrap();
    assert!(name.ends_with("(renamed)"), "{name}");
    assert_eq!(details["ids"]["bic"].as_array().unwrap().len(), 18);
    assert_eq!(details["isin_count"], 120);
    assert_eq!(fame_after, fame);
    assert_eq!(
        details["relations"]["IS_DIRECTLY_CONSOLIDATED_BY"],
        json!(["969500TJ5KRTCJQWXH05"])
    );
    assert_eq!(
        details["relations"]["IS_FUND-MANAGED_BY"],
        json!(["0292004558B0R5B7I133"])
    );
    assert!(details.get("record").is_none() && details.get("relations_named").is_none());
    // Quest's record did not change: only its ended relationship goes, the rest stays.
    let (_, _, _, details, _) = card(&pool, QUEST).await.unwrap();
    assert!(
        details["relations"]
            .get("IS_DIRECTLY_CONSOLIDATED_BY")
            .is_none(),
        "{details}"
    );
    assert_eq!(
        details["relations"]["IS_ULTIMATELY_CONSOLIDATED_BY"],
        json!([FBN])
    );
    assert_eq!(details["ids"]["qcc"], json!(["QNGSRR4P8G"]));

    // The same delta again: nothing is read or written.
    let again = versions(&pool).await;
    run::run_once(importer, &ctx, Run::Update, |_| {})
        .await
        .unwrap();
    assert_eq!(versions(&pool).await, again);

    // A shared gleif.org link, in any of its spellings, joins its card (the gleif source's
    // spellings).
    if !pinakes_core::test_support::has_sources(&["gleif"]) {
        return;
    }
    for link in [
        format!("https://www.gleif.org/lei/{CREDIT_AGRICOLE}"),
        format!("lei:{}", CREDIT_AGRICOLE.to_lowercase()),
        format!("https://api.gleif.org/api/v1/lei-records/{CREDIT_AGRICOLE}"),
    ] {
        let root = pinakes_core::alias::root(&link).map_or(link.clone(), |a| a.root);
        let found = join::find(&pool, &["gleif"], &root).await.unwrap();
        assert_eq!(
            found.card.map(|c| c.source_id).as_deref(),
            Some(CREDIT_AGRICOLE),
            "{link}"
        );
    }
    // Built from its card, a link shows the facts a fetched GLEIF card shows.
    let found = join::find(&pool, &["gleif"], &format!("lei:{CREDIT_AGRICOLE}"))
        .await
        .unwrap()
        .card
        .unwrap();
    let doc = join::document(&found, &format!("lei:{CREDIT_AGRICOLE}")).unwrap();
    assert_eq!(doc.site, "GLEIF");
    assert_eq!(doc.attributes["jurisdiction"], "FR");
    assert_eq!(
        doc.open_in[0].url,
        format!("https://www.gleif.org/lei/{CREDIT_AGRICOLE}")
    );
    let facts = join::card_facts(&doc).unwrap();
    assert_eq!(facts["lei"], CREDIT_AGRICOLE);
    assert!(!facts.contains_key("page_url") || facts["page_url"].contains(CREDIT_AGRICOLE));
}

/// Each path's body.
#[derive(Clone, Default)]
struct Files(Arc<Mutex<HashMap<String, Vec<u8>>>>);
impl Files {
    fn put(&self, path: &str, body: Vec<u8>) {
        self.0.lock().unwrap().insert(path.to_owned(), body);
    }
    async fn serve(&self) -> String {
        use axum::{http::StatusCode, response::IntoResponse};
        let files = self.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let files = files.clone();
            async move {
                match files.0.lock().unwrap().get(uri.path()).cloned() {
                    Some(body) => body.into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }
}
fn publishes(base: &str, date: &str, tag: &str) -> Vec<u8> {
    let file = |kind: &str, which: &str| json!({"csv": {"url": format!("{base}/files/{tag}-{kind}-{which}.csv.zip")}});
    let deltas = |kind: &str| json!({"IntraDay": file(kind, "intra-day"), "LastDay": file(kind, "last-day"), "LastWeek": file(kind, "last-week"), "LastMonth": file(kind, "last-month")});
    serde_json::to_vec(&json!({"data": {
        "publish_date": date,
        "lei2": {"full_file": file("lei2", "golden-copy"), "delta_files": deltas("lei2")},
        "rr": {"full_file": file("rr", "golden-copy"), "delta_files": deltas("rr")},
    }}))
    .unwrap()
}

/// From GLEIF's APIs (a local server answering as they do): the full files zipped and the
/// mapping files the mapping API names; then the day's delta of the next copy; a copy whose
/// files are broken is refused, and a file on another host is not read.
#[sqlx::test(migrations = "../../migrations")]
async fn gleif_reads_the_official_publication(pool: PgPool) {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(&pool, root.path());
    let files = Files::default();
    let base = files.serve().await;
    files.put("/publishes", publishes(&base, "2026-12-03 00:00:00", "a"));
    files.put(
        "/files/a-lei2-golden-copy.csv.zip",
        zipped("a-lei2.csv", &fixture("lei2.csv")),
    );
    files.put(
        "/files/a-rr-golden-copy.csv.zip",
        zipped("a-rr.csv", &fixture("rr.csv")),
    );
    for (_, kind) in gleif::MAPPING_FILES {
        files.put(
            &format!("/mapping/{kind}-lei/latest"),
            serde_json::to_vec(&json!({"data": {"attributes": {"downloadLink": format!("{base}/mapping/{kind}.zip")}}}))
                .unwrap(),
        );
        files.put(
            &format!("/mapping/{kind}.zip"),
            zipped(&format!("lei-{kind}.csv"), &fixture(&format!("{kind}.csv"))),
        );
    }
    let importer = Arc::new(
        gleif::Gleif::new(gleif::Source::Official, "test@example.org")
            .unwrap()
            .with_apis(&format!("{base}/publishes"), &format!("{base}/mapping/")),
    );
    run::run_once(importer.clone(), &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    assert_eq!(versions(&pool).await.len(), 8);
    let (_, _, _, details, _) = card(&pool, CREDIT_AGRICOLE).await.unwrap();
    assert_eq!(details["ids"]["mic"].as_array().unwrap().len(), 2);
    let state = store::state(&pool, Catalogue::Gleif)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        state.position.as_ref().unwrap()["version"],
        "2026-12-03 00:00:00"
    );

    // Eight hours later: the day's delta.
    files.put("/publishes", publishes(&base, "2026-12-03 08:00:00", "b"));
    files.put(
        "/files/b-lei2-last-day.csv.zip",
        zipped("b-lei2.csv", &fixture("lei2-delta.csv")),
    );
    files.put(
        "/files/b-rr-last-day.csv.zip",
        zipped("b-rr.csv", &fixture("rr-delta.csv")),
    );
    let (_, written) = run::run_once(importer.clone(), &ctx, Run::Update, |_| {})
        .await
        .unwrap();
    assert_eq!((written.inserted, written.removed), (1, 1), "{written:?}");

    // The next copy's files are broken, cut off (a whole stream that ends early, or one whose
    // data ends before its stated size) or damaged (another CRC-32): refused, nothing written or
    // removed.
    let before = versions(&pool).await;
    files.put("/publishes", publishes(&base, "2026-12-03 16:00:00", "c"));
    files.put(
        "/files/c-rr-last-day.csv.zip",
        zipped("c-rr.csv", &fixture("rr-delta.csv")),
    );
    let whole = zipped("c-lei2.csv", &fixture("lei2-delta.csv"));
    // Complete, but not the file the archive states (its CRC-32).
    let mut damaged = whole.clone();
    damaged[14] ^= 1;
    for body in [
        b"PK\x03\x04 broken".to_vec(),
        whole[..whole.len() * 2 / 3].to_vec(),
        whole[..whole.len() - b"PK\x01\x02".len() - 1].to_vec(),
        damaged,
    ] {
        files.put("/files/c-lei2-last-day.csv.zip", body);
        let failed = run::run_once(importer.clone(), &ctx, Run::Update, |_| {}).await;
        assert!(failed.is_err());
        assert_eq!(versions(&pool).await, before);
    }

    // A copy that names a file on another host: not read.
    files.put(
        "/publishes",
        serde_json::to_vec(&json!({"data": {"publish_date": "2026-12-04 00:00:00",
            "lei2": {"delta_files": {"LastDay": {"csv": {"url": "https://example.org/x.csv.zip"}}}},
            "rr": {"delta_files": {"LastDay": {"csv": {"url": "https://example.org/y.csv.zip"}}}}}}))
        .unwrap(),
    );
    let failed = run::run_once(importer, &ctx, Run::Update, |_| {}).await;
    assert!(failed.is_err());
    assert_eq!(versions(&pool).await, before);
}

/// A full import cut off on one copy and taken up when a newer copy is out starts over in a
/// generation of its own: the card of an entity the first copy held and the newer one does not
/// goes at its end.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cut_off_gleif_import_taken_up_on_a_new_copy_removes_the_gone_entity(pool: PgPool) {
    const GONE: &str = "097900BIIX0000168239";
    let root = tempfile::tempdir().unwrap();
    let ctx = context(&pool, root.path());
    let full = dir_of(
        root.path(),
        "full",
        &[("lei2.csv", "lei2.csv"), ("rr.csv", "rr.csv")],
    );
    let importer =
        Arc::new(gleif::Gleif::new(gleif::Source::Dir(full), "test@example.org").unwrap());
    let (state, _) = run::run_once(importer, &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    assert_eq!(versions(&pool).await.len(), 8);
    // Cut off on that copy; then a newer copy without one entity.
    let read = state.position.unwrap()["version"].clone();
    sqlx::query(
        "UPDATE catalogue_state SET run='import',phase='import',cursor=$1 WHERE catalogue='gleif'",
    )
    .bind(json!({"version": read}))
    .execute(&pool)
    .await
    .unwrap();
    let newer = dir_of(root.path(), "newer", &[("rr.csv", "rr.csv")]);
    let lei2: String = String::from_utf8(fixture("lei2.csv"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with(&format!("\"{GONE}\"")))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(newer.join("lei2.csv"), lei2).unwrap();
    let importer =
        Arc::new(gleif::Gleif::new(gleif::Source::Dir(newer), "test@example.org").unwrap());
    let (after, _) = run::run_once(importer, &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    assert_eq!(after.generation, state.generation + 1, "started over");
    assert_eq!(after.run, None);
    let all = versions(&pool).await;
    assert!(!all.contains_key(GONE), "{all:?}");
    assert_eq!(all.len(), 7);
}
