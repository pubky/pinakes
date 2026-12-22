//! The Open Food Facts importer through the daemon's own runner (`catalogue::run`) over a fresh
//! database, reading recorded real products (`tests/fixtures/catalogue/openfoodfacts`): from a
//! local directory and from a local server that serves the files as the database does. The first
//! import (cards, keys, facts, identifiers), an update from a delta file that writes only what
//! changed and removes a product that is no card now, the joins of shared links, and a broken
//! delta file refused.
use pinakes_core::{
    catalogue::{
        join, openfoodfacts,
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

const DELTA: &str = "openfoodfacts_products_1796515200_1796601600.json";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/catalogue/openfoodfacts/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}
fn gzipped(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    e.write_all(data).unwrap();
    e.finish().unwrap()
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
        "SELECT source_id,xmin::text||'/'||xmax::text FROM catalogue_card WHERE catalogue='openfoodfacts'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}
async fn card(pool: &PgPool, code: &str) -> Option<(String, String, Vec<String>, Value, f32)> {
    sqlx::query_as(
        "SELECT uri,name,keys,details || jsonb_build_object('ids', ids),fame FROM catalogue_card WHERE catalogue='openfoodfacts' AND source_id=$1",
    )
    .bind(code)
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
const TAXONOMIES: [(&str, &str); 3] = [
    ("brands.json", "brands.json"),
    ("categories.json", "categories.json"),
    ("labels.json", "labels.json"),
];

/// Pickles with a picture, packager codes and labels (renamed by the delta).
const PICKLES: &str = "0009300000383";
/// The same maker's pickles (restated unchanged by the delta).
const SAME: &str = "0009300000659";
/// Another product of theirs (another type of product in the delta: its card goes).
const OTHER: &str = "0009300000703";
/// A product with a brand and no name.
const BRAND_ONLY: &str = "0002000000271";
/// A product with neither: no card.
const NAMELESS: &str = "0001146901886";
/// The delta's two new products.
const NEW: [&str; 2] = ["2549934011440", "5901356012592"];

#[sqlx::test(migrations = "../../migrations")]
async fn openfoodfacts_imports_and_updates_from_a_delta_file(pool: PgPool) {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(&pool, root.path());
    let mut files = vec![("products.csv", "products.csv")];
    files.extend(TAXONOMIES);
    let full = dir_of(root.path(), "full", &files);
    let importer = Arc::new(
        openfoodfacts::OpenFoodFacts::new(openfoodfacts::Source::Dir(full), "test@example.org")
            .unwrap(),
    );
    run::run_once(importer, &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    // Seven products: one with neither a name nor a brand is no card.
    let all = versions(&pool).await;
    assert_eq!(all.len(), 6, "{all:?}");
    assert!(!all.contains_key(NAMELESS));

    let (uri, name, keys, details, fame) = card(&pool, PICKLES).await.unwrap();
    // The open_food_facts source's root: a shared product link and the card are one.
    assert_eq!(
        uri,
        format!("https://world.openfoodfacts.org/product/{PICKLES}")
    );
    assert_eq!(name, "HAMBURGER DILL CHIPS");
    assert!(keys.contains(&format!("gtin:{PICKLES}")), "{keys:?}");
    assert_eq!(details["card"]["site"], "Open Food Facts");
    assert_eq!(details["card"]["facts"]["gtin"], PICKLES);
    assert!(details["card"]["image"]
        .as_str()
        .unwrap()
        .starts_with("https://images.openfoodfacts.org/images/products/000/930/000/0383/front_"));
    // Every identifier the database gives: the barcode's forms, the packagers' codes, and the
    // Wikidata items and food codes its taxonomies give the product's tags.
    let ids = &details["ids"];
    assert_eq!(ids["gtin13"], json!([PICKLES]));
    assert_eq!(ids["gtin14"], json!([format!("0{PICKLES}")]));
    assert_eq!(ids["upc_a"], json!([&PICKLES[1..]]));
    assert!(
        !ids["packager_code"].as_array().unwrap().is_empty(),
        "{ids}"
    );
    assert!(
        !ids["label_wikidata"].as_array().unwrap().is_empty(),
        "{ids}"
    );
    // A product with a picture ranks above one without.
    let (_, _, _, _, plain_fame) = card(&pool, "0000105000011").await.unwrap();
    assert!(fame > plain_fame, "{fame} {plain_fame}");
    // A product with only a brand is named by it.
    let (_, brand_name, _, _, _) = card(&pool, BRAND_ONLY).await.unwrap();
    assert_eq!(brand_name, "Monoprix Bio");

    // The update: two new products, one renamed, one restated unchanged, one now another type of
    // product, and a line that is no document.
    let before = versions(&pool).await;
    let mut files = vec![(DELTA, DELTA)];
    files.extend(TAXONOMIES);
    let delta = dir_of(root.path(), "delta", &files);
    let importer = Arc::new(
        openfoodfacts::OpenFoodFacts::new(openfoodfacts::Source::Dir(delta), "test@example.org")
            .unwrap(),
    );
    let (_, written) = run::run_once(importer.clone(), &ctx, Run::Update, |_| {})
        .await
        .unwrap();
    assert_eq!(
        (written.inserted, written.changed, written.removed),
        (2, 1, 1),
        "{written:?}"
    );
    let after = versions(&pool).await;
    for (id, version) in &before {
        if ![PICKLES, OTHER].contains(&id.as_str()) {
            assert_eq!(after.get(id), Some(version), "{id} rewritten");
        }
    }
    assert!(after.contains_key(SAME));
    assert!(
        !after.contains_key(OTHER),
        "another type of product: its card goes"
    );
    for code in NEW {
        assert!(after.contains_key(code), "{code}");
    }
    let (_, name, _, details, _) = card(&pool, PICKLES).await.unwrap();
    assert!(name.ends_with("(renamed)"), "{name}");
    assert!(!details["ids"]["packager_code"]
        .as_array()
        .unwrap()
        .is_empty());

    // The same delta again: nothing is read or written.
    let again = versions(&pool).await;
    run::run_once(importer, &ctx, Run::Update, |_| {})
        .await
        .unwrap();
    assert_eq!(versions(&pool).await, again);

    // A shared product link, in another language's spelling, joins its card (the
    // open_food_facts source's spellings).
    if !pinakes_core::test_support::has_sources(&["open_food_facts"]) {
        return;
    }
    for link in [
        format!("https://world.openfoodfacts.org/product/{PICKLES}"),
        format!("https://fr.openfoodfacts.org/produit/{PICKLES}/hamburger-dill-chips"),
    ] {
        let root = pinakes_core::alias::root(&link).map_or(link.clone(), |a| a.root);
        let found = join::find(&pool, &["openfoodfacts"], &root).await.unwrap();
        assert_eq!(
            found.card.map(|c| c.source_id).as_deref(),
            Some(PICKLES),
            "{link}"
        );
    }
    // Built from its card, a link shows the facts a fetched product card shows, with the
    // database's credit.
    let link = format!("https://world.openfoodfacts.org/product/{PICKLES}");
    let found = join::find(&pool, &["openfoodfacts"], &link)
        .await
        .unwrap()
        .card
        .unwrap();
    let doc = join::document(&found, &link).unwrap();
    assert_eq!(doc.site, "Open Food Facts");
    let facts = join::card_facts(&doc).unwrap();
    assert_eq!(facts["gtin"], PICKLES);
}

/// Each path's body, the paths read (`GET`), and the time every file names.
#[derive(Clone)]
struct Files(
    Arc<Mutex<HashMap<String, Vec<u8>>>>,
    Arc<Mutex<Vec<String>>>,
    Arc<Mutex<&'static str>>,
);
impl Default for Files {
    /// The export's version is its time: a day after the start of the delta file's span (the
    /// importer reads the deltas from a day before it).
    fn default() -> Self {
        let modified = Arc::new(Mutex::new("Mon, 07 Dec 2026 00:00:00 GMT"));
        Self(Default::default(), Default::default(), modified)
    }
}
impl Files {
    fn put(&self, path: &str, body: Vec<u8>) {
        self.0.lock().unwrap().insert(path.to_owned(), body);
    }
    async fn serve(&self) -> String {
        use axum::{http::StatusCode, response::IntoResponse};
        let files = self.clone();
        let app = axum::Router::new().fallback(
            move |method: axum::http::Method, uri: axum::http::Uri| {
                let files = files.clone();
                async move {
                    if method == axum::http::Method::GET {
                        files.1.lock().unwrap().push(uri.path().to_owned());
                    }
                    let modified = *files.2.lock().unwrap();
                    match files.0.lock().unwrap().get(uri.path()).cloned() {
                        Some(body) => {
                            ([(axum::http::header::LAST_MODIFIED, modified)], body).into_response()
                        }
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }
}

/// From the database's files (a local server holding them as it does): the export gzipped and
/// the taxonomies, then the delta files its list names; a broken delta file is refused.
#[sqlx::test(migrations = "../../migrations")]
async fn openfoodfacts_reads_the_official_files(pool: PgPool) {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(&pool, root.path());
    let files = Files::default();
    let base = files.serve().await;
    files.put("/data/products.csv.gz", gzipped(&fixture("products.csv")));
    for (name, _) in TAXONOMIES {
        files.put(&format!("/data/taxonomies/{name}"), fixture(name));
    }
    files.put("/data/delta/index.txt", b"".to_vec());
    let importer = Arc::new(
        openfoodfacts::OpenFoodFacts::new(openfoodfacts::Source::Official, "test@example.org")
            .unwrap()
            .with_files(
                &format!("{base}/data/products.csv.gz"),
                &format!("{base}/data/delta/index.txt"),
                &format!("{base}/data/taxonomies/"),
            ),
    );
    run::run_once(importer.clone(), &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    assert_eq!(versions(&pool).await.len(), 6);
    let (_, _, _, details, _) = card(&pool, PICKLES).await.unwrap();
    assert!(!details["ids"]["label_wikidata"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(store::state(&pool, Catalogue::Openfoodfacts)
        .await
        .unwrap()
        .unwrap()
        .position
        .is_some());

    // The list names the day's delta file: read, gzipped as the database writes it.
    let name = format!("{DELTA}.gz");
    files.put(&format!("/data/delta/{name}"), gzipped(&fixture(DELTA)));
    files.put("/data/delta/index.txt", format!("{name}\n").into_bytes());
    let (_, written) = run::run_once(importer.clone(), &ctx, Run::Update, |_| {})
        .await
        .unwrap();
    assert_eq!((written.inserted, written.removed), (2, 1), "{written:?}");

    // The next file is broken: refused, nothing written or removed.
    let before = versions(&pool).await;
    let broken = "openfoodfacts_products_1796601600_1796688000.json.gz";
    files.put(
        &format!("/data/delta/{broken}"),
        b"\x1f\x8b broken".to_vec(),
    );
    files.put(
        "/data/delta/index.txt",
        format!("{name}\n{broken}\n").into_bytes(),
    );
    let failed = run::run_once(importer.clone(), &ctx, Run::Update, |_| {}).await;
    assert!(failed.is_err());
    assert_eq!(versions(&pool).await, before);

    // The next update waits for a newer export: the one the cards hold is not read again.
    let exports = || {
        let read = files.1.lock().unwrap();
        read.iter()
            .filter(|p| *p == "/data/products.csv.gz")
            .count()
    };
    let update = || run::run_once(importer.clone(), &ctx, Run::Update, |_| {});
    update().await.unwrap();
    assert_eq!(exports(), 1);
    // Nor for a day missing from the list.
    let later = "openfoodfacts_products_1796774400_1796860800.json.gz";
    let list = |names: &str| files.put("/data/delta/index.txt", names.as_bytes().to_vec());
    list(&format!("{name}\n{later}\n"));
    update().await.unwrap();
    assert_eq!(exports(), 1);
    *files.2.lock().unwrap() = "Wed, 09 Dec 2026 00:00:00 GMT";
    update().await.unwrap();
    assert_eq!(exports(), 2);
}

/// The deltas after one refused before the export's time are applied, and end its refusal.
#[sqlx::test(migrations = "../../migrations")]
async fn a_newer_openfoodfacts_delta_ends_a_refusal(pool: PgPool) {
    let root = tempfile::tempdir().unwrap();
    let ctx = context(&pool, root.path());
    let files = Files::default();
    let base = files.serve().await;
    files.put("/data/products.csv.gz", gzipped(&fixture("products.csv")));
    for (name, _) in TAXONOMIES {
        files.put(&format!("/data/taxonomies/{name}"), fixture(name));
    }
    let importer = Arc::new(
        openfoodfacts::OpenFoodFacts::new(openfoodfacts::Source::Official, "test@example.org")
            .unwrap()
            .with_files(
                &format!("{base}/data/products.csv.gz"),
                &format!("{base}/data/delta/index.txt"),
                &format!("{base}/data/taxonomies/"),
            ),
    );
    let broken = "openfoodfacts_products_1796515200_1796558400.json.gz";
    let next = "openfoodfacts_products_1796558400_1796688000.json.gz";
    let delta = |name: &str, body: Vec<u8>| files.put(&format!("/data/delta/{name}"), body);
    delta(broken, b"\x1f\x8b broken".to_vec());
    delta(next, gzipped(&fixture(DELTA)));
    delta("index.txt", format!("{broken}\n{next}\n").into_bytes());
    run::run_once(importer.clone(), &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    let update = || run::run_once(importer.clone(), &ctx, Run::Update, |_| {});
    assert!(update().await.is_err());
    let refused = "SELECT position->>'refused' FROM catalogue_state";
    let refused = || sqlx::query_scalar::<_, Option<String>>(refused).fetch_one(&pool);
    assert_eq!(refused().await.unwrap().as_deref(), Some(broken));
    let (_, written) = update().await.unwrap();
    assert_eq!((written.inserted, written.removed), (2, 1), "{written:?}");
    assert_eq!(refused().await.unwrap(), None);
}

/// A full import cut off on one export and taken up when a newer export is out starts over in a
/// generation of its own: the card of a product the first export held and the newer one does not
/// goes at its end.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cut_off_openfoodfacts_import_taken_up_on_a_new_export_removes_the_gone_product(
    pool: PgPool,
) {
    const GONE: &str = "0000101209159";
    let root = tempfile::tempdir().unwrap();
    let ctx = context(&pool, root.path());
    let mut files = vec![("products.csv", "products.csv")];
    files.extend(TAXONOMIES);
    let full = dir_of(root.path(), "full", &files);
    let importer = Arc::new(
        openfoodfacts::OpenFoodFacts::new(openfoodfacts::Source::Dir(full), "test@example.org")
            .unwrap(),
    );
    let (state, _) = run::run_once(importer, &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    assert_eq!(versions(&pool).await.len(), 6);
    // Cut off on that export; then a newer export without one product.
    let read = state.position.unwrap()["version"].clone();
    sqlx::query("UPDATE catalogue_state SET run='import',phase='import',cursor=$1 WHERE catalogue='openfoodfacts'")
        .bind(json!({"version": read}))
        .execute(&pool)
        .await
        .unwrap();
    let newer = dir_of(root.path(), "newer", &TAXONOMIES);
    let products: String = String::from_utf8(fixture("products.csv"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with(&format!("{GONE}\t")))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(newer.join("products.csv"), products).unwrap();
    let importer = Arc::new(
        openfoodfacts::OpenFoodFacts::new(openfoodfacts::Source::Dir(newer), "test@example.org")
            .unwrap(),
    );
    let (after, _) = run::run_once(importer, &ctx, Run::Import, |_| {})
        .await
        .unwrap();
    assert_eq!(after.generation, state.generation + 1, "started over");
    assert_eq!(after.run, None);
    let all = versions(&pool).await;
    assert!(!all.contains_key(GONE), "{all:?}");
    assert_eq!(all.len(), 5);
}
