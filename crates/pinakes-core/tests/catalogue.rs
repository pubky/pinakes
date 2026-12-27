//! The catalogue importer base, proved with a fixture importer over a fresh database: a full
//! import, a re-import that rewrites only changed cards and removes the ones it no longer reads,
//! an update, resuming after a failure and after a restart, the catalogue's lock, the wait for
//! free disk, one large full import at a time, the drop, the switches and the metrics.
mod common;

use anyhow::Result;
use async_trait::async_trait;
use pinakes_core::{
    catalogue::{
        run::{self, Context, Importer, Job, Next, Pace, Plan, Run, SessionLock, UpdateEnd},
        store::{self, State},
        Card, Catalogue, CataloguesConfig,
    },
    config::Config,
    telemetry::Metrics,
};
use serde_json::json;
use sqlx::PgPool;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::{watch, Notify};

/// A catalogue "dump" of cards, written `batch` at a time with the next index as the cursor.
struct Fixture {
    catalogue: Catalogue,
    items: Mutex<Vec<Card>>,
    batch: usize,
    /// The next run the importer asks for; none: nothing is due.
    next: Mutex<Option<Run>>,
    /// Fail the next import after writing this many batches.
    fail_after: Mutex<Option<usize>>,
    /// Stop after the first batch until notified (a run in progress).
    gate: Option<Arc<Notify>>,
    /// Notified when the first batch is written.
    entered: Arc<Notify>,
    /// The cursor each run started from.
    started_from: Mutex<Vec<Option<serde_json::Value>>>,
    /// For an update: the cards that changed and the source IDs removed upstream.
    changes: Mutex<(Vec<Card>, Vec<String>)>,
    /// How an update ends.
    update_end: Mutex<UpdateEnd>,
    /// The upstream time a run states (`Job::set_upstream_at`); none: it states nothing.
    current: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
    /// Panic once, in the next import.
    panic_once: AtomicBool,
    /// Fail once, in the next import, when its gate opens.
    fail_at_gate: AtomicBool,
    /// Say the next import may read far fewer cards than the catalogue holds.
    expect_shrink: AtomicBool,
    /// Start the next import over in a generation of its own, dropping a cut-off attempt's cursor
    /// (`Job::new_generation`, as an importer does for another dump).
    start_over: AtomicBool,
    /// Refuse what the next import reads (`Job::refuse` of version `v1`), and end the imports
    /// after it at once while `v1` is refused (`Job::still_refused`).
    refuse: AtomicBool,
    /// Ask for a full import (`--request`) while the next import runs.
    request_during: AtomicBool,
    /// The imports started.
    imports: AtomicUsize,
    /// Plan a full import at every step.
    always_import: AtomicBool,
    /// The backend that held the catalogue's lock as each run started.
    lock_holders: Mutex<Vec<Option<i32>>>,
    /// Ask for a full import at every step until one has finished (as importers do), not once.
    import_until_done: AtomicBool,
    need: u64,
}
impl Fixture {
    fn new(catalogue: Catalogue, items: Vec<Card>) -> Self {
        Self {
            catalogue,
            items: Mutex::new(items),
            batch: 10,
            next: Mutex::new(Some(Run::Import)),
            fail_after: Mutex::new(None),
            gate: None,
            entered: Arc::default(),
            started_from: Mutex::default(),
            changes: Mutex::default(),
            update_end: Mutex::new(UpdateEnd::Done),
            current: Mutex::default(),
            panic_once: AtomicBool::new(false),
            fail_at_gate: AtomicBool::new(false),
            expect_shrink: AtomicBool::new(false),
            start_over: AtomicBool::new(false),
            refuse: AtomicBool::new(false),
            request_during: AtomicBool::new(false),
            imports: AtomicUsize::new(0),
            always_import: AtomicBool::new(false),
            lock_holders: Mutex::default(),
            import_until_done: AtomicBool::new(false),
            need: 1000,
        }
    }
}
#[async_trait]
impl Importer for Fixture {
    fn catalogue(&self) -> Catalogue {
        self.catalogue
    }
    fn disk_need(&self, _run: Run, _state: &State) -> u64 {
        self.need
    }
    async fn plan(&self, state: &State) -> Result<Plan> {
        if self.always_import.load(Ordering::SeqCst)
            || (self.import_until_done.load(Ordering::SeqCst) && state.last_import_at.is_none())
        {
            return Ok(Plan::Run(Run::Import));
        }
        Ok(match self.next.lock().unwrap().take() {
            Some(run) => Plan::Run(run),
            None => Plan::Wait(Duration::from_secs(3600)),
        })
    }
    async fn import(&self, job: &mut Job<'_>) -> Result<()> {
        self.started_from
            .lock()
            .unwrap()
            .push(job.cursor().cloned());
        let holder = lock_holder(job.pool(), self.catalogue).await;
        self.lock_holders.lock().unwrap().push(holder);
        if self.panic_once.swap(false, Ordering::SeqCst) {
            panic!("the fixture importer panicked");
        }
        if self.expect_shrink.swap(false, Ordering::SeqCst) {
            job.expect_shrink();
        }
        if self.start_over.swap(false, Ordering::SeqCst) {
            job.new_generation().await?;
        }
        self.imports.fetch_add(1, Ordering::SeqCst);
        job.reading(json!("v1"));
        if job.refused_before(&json!("v1")) {
            return Err(job.still_refused("version v1"));
        }
        if self.request_during.swap(false, Ordering::SeqCst) {
            run::request_import(job.pool(), self.catalogue, "asked for while it ran").await?;
        }
        if self.refuse.swap(false, Ordering::SeqCst) {
            return Err(job.refuse(json!("v1"), "refused", "v1 can't be applied"));
        }
        let start = job.cursor().and_then(|c| c["next"].as_u64()).unwrap_or(0) as usize;
        let items = self.items.lock().unwrap().clone();
        let mut written = 0;
        for at in (start..items.len()).step_by(self.batch) {
            let fail = *self.fail_after.lock().unwrap();
            if fail == Some(written) {
                *self.fail_after.lock().unwrap() = None;
                anyhow::bail!("the fixture dump broke off");
            }
            let end = (at + self.batch).min(items.len());
            job.write(&items[at..end], json!({ "next": end })).await?;
            written += 1;
            if written == 1 {
                self.entered.notify_one();
                if let Some(gate) = &self.gate {
                    gate.notified().await;
                    if self.fail_at_gate.swap(false, Ordering::SeqCst) {
                        anyhow::bail!("the fixture dump broke off");
                    }
                }
            }
        }
        job.upstream_version("2026-11-24").await?;
        if let Some(at) = *self.current.lock().unwrap() {
            job.set_upstream_at(at);
        }
        Ok(())
    }
    async fn update(&self, job: &mut Job<'_>) -> Result<UpdateEnd> {
        self.started_from
            .lock()
            .unwrap()
            .push(job.cursor().cloned());
        let (changed, removed) = std::mem::take(&mut *self.changes.lock().unwrap());
        job.write(&changed, json!({ "step": "written" })).await?;
        job.remove(&removed, json!({ "step": "removed" })).await?;
        // The next update starts one sequence on.
        let sequence = job
            .position()
            .and_then(|p| p["sequence"].as_u64())
            .unwrap_or(0);
        job.set_position(json!({ "sequence": sequence + 1 }));
        if let Some(at) = *self.current.lock().unwrap() {
            job.set_upstream_at(at);
        }
        Ok(*self.update_end.lock().unwrap())
    }
}

/// A directory of a test's own (a new one with a random name: `create_dir` refuses one that
/// exists), removed when it is dropped.
struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new() -> Self {
        loop {
            let mut random = [0u8; 8];
            getrandom::fill(&mut random).unwrap();
            let name: String = random.iter().map(|b| format!("{b:02x}")).collect();
            let dir = std::env::temp_dir().join(format!("pinakes-catalogue-test-{name}"));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{}: {e}", dir.display()),
            }
        }
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn card(n: usize) -> Card {
    Card {
        source_id: format!("Q{n}"),
        uri: format!("https://en.wikipedia.org/wiki/Item_{n}"),
        r#type: "Thing".into(),
        name: format!("Item {n}"),
        labels: vec!["Some Genre".into()],
        keys: vec![format!("wikidata:Q{n}")],
        fame: (n as f32) / 100.0,
        ..Card::default()
    }
}
fn cards(n: usize) -> Vec<Card> {
    (0..n).map(card).collect()
}
/// A runner's context over its own temporary `catalogues.dir` (removed with the `TempDir`), with
/// short waits.
fn context(pool: &PgPool, free: Arc<AtomicU64>) -> (Context, TempDir) {
    let dir = TempDir::new();
    let mut config = Config::default();
    config.catalogues.dir = dir.0.to_string_lossy().into_owned();
    let mut ctx = Context::new(pool.clone(), Arc::new(config));
    ctx.free_disk = Arc::new(move |_| Ok(free.load(Ordering::SeqCst)));
    ctx.pace = Pace {
        retry: Duration::from_millis(20),
        disk: Duration::from_millis(20),
        turn: Duration::from_millis(20),
        lock_check: Duration::from_millis(100),
    };
    (ctx, dir)
}
/// The tests that run an importer's task (`run::run`) run one at a time: a task sets
/// `pinakes_catalogue_waiting_seconds`, one gauge for the whole binary, which
/// `the_waiting_gauge_counts_how_long_a_task_waits` reads. Every test that spawns a task holds it.
static TASKS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// How long a test waits for what a task does: long, so a loaded build slot doesn't fail it.
const DEADLINE: Duration = Duration::from_secs(60);
fn plenty() -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(u64::MAX))
}
async fn state(pool: &PgPool, catalogue: Catalogue) -> State {
    store::state(pool, catalogue).await.unwrap().unwrap()
}
async fn count(pool: &PgPool, catalogue: Catalogue) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM catalogue_card WHERE catalogue=$1")
        .bind(catalogue.name())
        .fetch_one(pool)
        .await
        .unwrap()
}
/// Each row's source ID with its transaction ID and updated time: unchanged only when the row
/// was not written.
async fn versions(pool: &PgPool) -> Vec<(String, String, chrono::DateTime<chrono::Utc>)> {
    sqlx::query_as("SELECT source_id,xmin::text,updated_at FROM catalogue_card ORDER BY source_id")
        .fetch_all(pool)
        .await
        .unwrap()
}
async fn until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let started = std::time::Instant::now();
    while started.elapsed() < DEADLINE {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// A full import writes every card, normalized, and records the run; a re-import rewrites only
/// the card whose content changed, stamps the unchanged ones without rewriting their content,
/// and removes the card it no longer reads; an update writes only what changed and removes
/// what was removed upstream, touching no other row.
#[sqlx::test(migrations = "../../migrations")]
async fn imports_rewrite_only_changed_cards_and_remove_unseen_ones(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Fixture::new(Catalogue::Wikidata, cards(25));
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.phase.as_str(), s.run.as_deref()), ("idle", None));
    assert_eq!((s.generation, s.cards, s.cursor), (1, 25, None));
    assert!(s.last_import_at.is_some() && s.last_update_at.is_none());
    assert_eq!(s.upstream_version.as_deref(), Some("2026-11-24"));
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 25);
    let (uri, labels, keys, generation): (String, Vec<String>, Vec<String>, i64) = sqlx::query_as(
        "SELECT uri,labels,keys,seen_generation FROM catalogue_card WHERE source_id='Q3'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(uri, "https://en.wikipedia.org/wiki/Item_3");
    assert_eq!(
        (labels, keys),
        (
            vec!["some-genre".to_owned()],
            // The card's own link's key, then its own keys.
            vec![
                pinakes_core::catalogue::link_key(&uri).unwrap(),
                "wikidata:Q3".to_owned()
            ]
        )
    );
    assert_eq!(generation, 1);
    let before = versions(&pool).await;

    // The dump changes: Q7 is renamed, Q5 is gone.
    {
        let mut items = fixture.items.lock().unwrap();
        items[7].name = "Item seven".into();
        items.remove(5);
    }
    *fixture.next.lock().unwrap() = Some(Run::Import);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.generation, s.cards), (2, 24));
    let after = versions(&pool).await;
    assert_eq!(after.len(), 24);
    assert!(!after.iter().any(|(id, _, _)| id == "Q5"));
    for (id, _, updated_at) in &after {
        let (_, _, was) = before.iter().find(|(b, _, _)| b == id).unwrap();
        // Only the changed card's content was rewritten.
        assert_eq!(updated_at != was, id == "Q7", "{id}");
    }
    let unseen: i64 =
        sqlx::query_scalar("SELECT count(*) FROM catalogue_card WHERE seen_generation<>2")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(unseen, 0);
    let name: String = sqlx::query_scalar("SELECT name FROM catalogue_card WHERE source_id='Q7'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "Item seven");

    // An update: Q8 changes, Q9 is removed upstream, Q10 comes again unchanged.
    let before = versions(&pool).await;
    let mut q8 = card(8);
    q8.description = Some("changed".into());
    *fixture.changes.lock().unwrap() = (vec![q8, card(10)], vec!["Q9".into()]);
    *fixture.next.lock().unwrap() = Some(Run::Update);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(
        (s.generation, s.cards, s.run, s.cursor),
        (2, 23, None, None)
    );
    assert!(s.last_update_at.is_some());
    let after = versions(&pool).await;
    assert_eq!(after.len(), 23);
    for (id, xmin, _) in &after {
        let (_, was, _) = before.iter().find(|(b, _, _)| b == id).unwrap();
        // An update writes no row but the changed one, not even a stamp.
        assert_eq!(xmin != was, id == "Q8", "{id}");
    }
    // The position the update left is kept for the next, which starts from it.
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(s.position, Some(json!({"sequence": 1})));
    *fixture.next.lock().unwrap() = Some(Run::Update);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(s.position, Some(json!({"sequence": 2})));
    // A full import keeps it too.
    *fixture.next.lock().unwrap() = Some(Run::Import);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    assert_eq!(
        state(&pool, Catalogue::Wikidata).await.position,
        Some(json!({"sequence": 2}))
    );
    // Nothing is due: the task waits.
    assert!(matches!(
        run::step(&fixture, &ctx).await.unwrap(),
        Next::Wait(_)
    ));
}

/// A run that fails keeps its cursor: the next step resumes there, in the same generation, and
/// removes nothing a failed import did not read. The task records the failure and tries again.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failed_import_resumes_from_its_cursor(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    // A first import of 25 that breaks off after one batch.
    let fixture = Fixture::new(Catalogue::Tranco, cards(25));
    let tranco = |c: Card| Card {
        uri: format!("https://{}.example/", c.source_id.to_lowercase()),
        r#type: "WebSite".into(),
        ..c
    };
    *fixture.items.lock().unwrap() = cards(25).into_iter().map(tranco).collect();
    *fixture.fail_after.lock().unwrap() = Some(1);
    let error = run::step(&fixture, &ctx).await.unwrap_err();
    assert!(error.to_string().contains("broke off"));
    let s = state(&pool, Catalogue::Tranco).await;
    assert_eq!(s.run.as_deref(), Some("import"));
    assert_eq!(s.cursor, Some(json!({"next": 10})));
    assert_eq!((s.generation, s.cards), (1, 10));
    assert!(s.last_import_at.is_none());
    // Resumed: from its cursor, same generation, all 25 at the end.
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    assert_eq!(
        *fixture.started_from.lock().unwrap(),
        [None, Some(json!({"next": 10}))]
    );
    let s = state(&pool, Catalogue::Tranco).await;
    assert_eq!((s.generation, s.cards, s.run), (1, 25, None));
    assert_eq!(count(&pool, Catalogue::Tranco).await, 25);

    // Through the task: a re-import that fails once is recorded and tried again.
    let fixture = Arc::new(Fixture::new(Catalogue::Tranco, vec![]));
    *fixture.items.lock().unwrap() = cards(25).into_iter().map(tranco).collect();
    *fixture.fail_after.lock().unwrap() = Some(2);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    until("the re-import after its failure", || async {
        state(&pool, Catalogue::Tranco).await.generation == 2
            && state(&pool, Catalogue::Tranco).await.run.is_none()
    })
    .await;
    let s = state(&pool, Catalogue::Tranco).await;
    assert_eq!(s.error_count, 1);
    assert_eq!(s.last_error.as_deref(), Some("unclassified"));
    assert_eq!(s.phase, "idle");
    assert_eq!(
        fixture.started_from.lock().unwrap()[1],
        Some(json!({"next": 20}))
    );
    stop.send(true).unwrap();
    task.await.unwrap();
}

/// A daemon stopped in the middle of a run (a restart) leaves the run and its cursor in the state
/// row; the next task resumes from there.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_cut_off_by_a_restart_resumes(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    let mut fixture = Fixture::new(Catalogue::Osm, vec![]);
    *fixture.items.lock().unwrap() = cards(30)
        .into_iter()
        .map(|c| Card {
            uri: format!("https://www.openstreetmap.org/node/{}", &c.source_id[1..]),
            r#type: "Place".into(),
            ..c
        })
        .collect();
    fixture.gate = Some(Arc::default());
    let fixture = Arc::new(fixture);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    tokio::time::timeout(DEADLINE, fixture.entered.notified())
        .await
        .unwrap();
    stop.send(true).unwrap();
    task.await.unwrap();
    let s = state(&pool, Catalogue::Osm).await;
    assert_eq!(
        (s.phase.as_str(), s.run.as_deref()),
        ("import", Some("import"))
    );
    assert_eq!(s.cursor, Some(json!({"next": 10})));
    // The large-import lock went with the stopped task.
    until("the large-import lock released", || async {
        match SessionLock::try_take(&pool, pinakes_core::locks::CATALOGUE_LARGE_IMPORT)
            .await
            .unwrap()
        {
            Some(lock) => {
                lock.release().await;
                true
            }
            None => false,
        }
    })
    .await;

    let again = Fixture::new(Catalogue::Osm, fixture.items.lock().unwrap().clone());
    *again.next.lock().unwrap() = None;
    let again = Arc::new(again);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(again.clone(), ctx.clone(), shutdown));
    until("the resumed import", || async {
        state(&pool, Catalogue::Osm).await.last_import_at.is_some()
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(
        *again.started_from.lock().unwrap(),
        [Some(json!({"next": 10}))]
    );
    let s = state(&pool, Catalogue::Osm).await;
    assert_eq!((s.generation, s.cards, s.run), (1, 30, None));
}

/// Two processes never import one catalogue: while another session holds its lock the task
/// waits, writing nothing (the state row is the importing process's), and goes on once it is
/// free. The drop takes the same lock.
#[sqlx::test(migrations = "../../migrations")]
async fn the_catalogue_lock_keeps_a_second_importer_out(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    let other = SessionLock::try_take(&pool, Catalogue::Software.lock_key())
        .await
        .unwrap()
        .unwrap();
    assert!(SessionLock::try_take(&pool, Catalogue::Software.lock_key())
        .await
        .unwrap()
        .is_none());
    let mut fixture = Fixture::new(Catalogue::Software, vec![]);
    *fixture.items.lock().unwrap() = cards(5)
        .into_iter()
        .map(|c| Card {
            source: "crates.io".into(),
            uri: format!("https://crates.io/crates/{}", c.source_id),
            r#type: "SoftwareSourceCode".into(),
            ..c
        })
        .collect();
    fixture.batch = 2;
    let fixture = Arc::new(fixture);
    // The importing process's row, as it left it.
    let before = store::ensure_state(&pool, Catalogue::Software)
        .await
        .unwrap();
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    // Many tries of the lock (one every 20 ms) leave the row as it was.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(state(&pool, Catalogue::Software).await, before);
    assert_eq!(count(&pool, Catalogue::Software).await, 0);
    assert!(fixture.started_from.lock().unwrap().is_empty());
    other.release().await;
    until("the import after the lock", || async {
        state(&pool, Catalogue::Software)
            .await
            .last_import_at
            .is_some()
    })
    .await;
    let s = state(&pool, Catalogue::Software).await;
    assert_eq!((s.cards, s.waiting), (5, None));
    // The task holds the lock while it runs, between runs too: a drop cannot take it.
    assert!(SessionLock::try_take(&pool, Catalogue::Software.lock_key())
        .await
        .unwrap()
        .is_none());
    stop.send(true).unwrap();
    task.await.unwrap();
    // Stopped, the lock is free again.
    until("the lock released", || async {
        match SessionLock::try_take(&pool, Catalogue::Software.lock_key())
            .await
            .unwrap()
        {
            Some(lock) => {
                lock.release().await;
                true
            }
            None => false,
        }
    })
    .await;
}

/// Short of free disk, a run does not start: the state says why, nothing is written and no
/// generation begins. With room it starts.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_waits_for_free_disk(pool: PgPool) {
    let free = Arc::new(AtomicU64::new(999));
    let (ctx, _dir) = context(&pool, free.clone());
    let fixture = Fixture::new(Catalogue::Musicbrainz, vec![]);
    *fixture.items.lock().unwrap() = cards(3)
        .into_iter()
        .map(|c| Card {
            uri: format!("https://musicbrainz.org/artist/{}", c.source_id),
            r#type: "MusicGroup".into(),
            ..c
        })
        .collect();
    let next = run::step(&fixture, &ctx).await.unwrap();
    assert_eq!(next, Next::Wait(ctx.pace.disk));
    let s = state(&pool, Catalogue::Musicbrainz).await;
    let waiting = s.waiting.unwrap();
    assert!(
        waiting.starts_with("free disk: the import needs"),
        "{waiting}"
    );
    assert_eq!((s.run, s.generation, s.phase.as_str()), (None, 0, "idle"));
    assert_eq!(count(&pool, Catalogue::Musicbrainz).await, 0);
    assert!(fixture.started_from.lock().unwrap().is_empty());
    // The large-import turn is not kept while it waits.
    let large = SessionLock::try_take(&pool, pinakes_core::locks::CATALOGUE_LARGE_IMPORT)
        .await
        .unwrap()
        .unwrap();
    large.release().await;
    free.store(1000, Ordering::SeqCst);
    // Planned again: the wait started nothing.
    *fixture.next.lock().unwrap() = Some(Run::Import);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Musicbrainz).await;
    assert_eq!((s.cards, s.waiting, s.generation), (3, None, 1));
}

/// One large full import at a time: while Wikidata's runs, OpenStreetMap's waits its turn; a
/// small catalogue's import and a large catalogue's update go ahead.
#[sqlx::test(migrations = "../../migrations")]
async fn large_full_imports_run_one_at_a_time(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let mut wikidata = Fixture::new(Catalogue::Wikidata, cards(15));
    let gate = Arc::new(Notify::new());
    wikidata.gate = Some(gate.clone());
    let wikidata = Arc::new(wikidata);
    let running = {
        let (wikidata, ctx) = (wikidata.clone(), ctx.clone());
        tokio::spawn(async move { run::step(&*wikidata, &ctx).await })
    };
    tokio::time::timeout(DEADLINE, wikidata.entered.notified())
        .await
        .unwrap();
    let place = |c: Card| Card {
        uri: format!("https://www.openstreetmap.org/node/{}", &c.source_id[1..]),
        r#type: "Place".into(),
        ..c
    };
    let osm = Fixture::new(Catalogue::Osm, cards(4).into_iter().map(place).collect());
    assert_eq!(
        run::step(&osm, &ctx).await.unwrap(),
        Next::Wait(ctx.pace.turn)
    );
    let s = state(&pool, Catalogue::Osm).await;
    assert!(s.waiting.unwrap().ends_with(run::TURN));
    assert_eq!((s.run, s.generation), (None, 0));
    // A small catalogue does not wait.
    let tranco = Fixture::new(
        Catalogue::Tranco,
        cards(2)
            .into_iter()
            .map(|c| Card {
                uri: format!("https://{}.example/", c.source_id.to_lowercase()),
                r#type: "WebSite".into(),
                ..c
            })
            .collect(),
    );
    assert_eq!(run::step(&tranco, &ctx).await.unwrap(), Next::Again);
    // Nor does a large catalogue's update.
    *osm.next.lock().unwrap() = Some(Run::Update);
    *osm.changes.lock().unwrap() = (cards(1).into_iter().map(place).collect(), vec![]);
    assert_eq!(run::step(&osm, &ctx).await.unwrap(), Next::Again);
    assert_eq!(count(&pool, Catalogue::Osm).await, 1);
    // Once Wikidata's import is done, OpenStreetMap's goes.
    gate.notify_one();
    assert_eq!(running.await.unwrap().unwrap(), Next::Again);
    *osm.next.lock().unwrap() = Some(Run::Import);
    assert_eq!(run::step(&osm, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Osm).await;
    assert_eq!((s.cards, s.waiting, s.generation), (4, None, 1));
}

/// The drop deletes a catalogue's cards and its state row, and nothing of another catalogue.
#[sqlx::test(migrations = "../../migrations")]
async fn a_drop_deletes_one_catalogue(pool: PgPool) {
    store::upsert(&pool, Catalogue::Wikidata, 1, &cards(30), None)
        .await
        .unwrap();
    let software: Vec<Card> = cards(3)
        .into_iter()
        .map(|c| Card {
            source: "flathub".into(),
            uri: format!("https://flathub.org/apps/{}", c.source_id),
            r#type: "SoftwareApplication".into(),
            ..c
        })
        .collect();
    store::upsert(&pool, Catalogue::Software, 1, &software, None)
        .await
        .unwrap();
    assert_eq!(state(&pool, Catalogue::Wikidata).await.cards, 30);
    let mut seen = vec![];
    let dropped = store::drop_catalogue(&pool, Catalogue::Wikidata, |n| seen.push(n))
        .await
        .unwrap();
    assert_eq!(dropped, 30);
    assert_eq!(seen.last(), Some(&30));
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 0);
    assert!(store::state(&pool, Catalogue::Wikidata)
        .await
        .unwrap()
        .is_none());
    assert_eq!(count(&pool, Catalogue::Software).await, 3);
    assert_eq!(state(&pool, Catalogue::Software).await.cards, 3);
}

/// A sweep reads the catalogue a page of `SWEEP_ROWS` at a time: past the first page, a full
/// import's end removes every card it did not see, wherever its page, and keeps the others; a
/// drop removes them all, page by page.
#[sqlx::test(migrations = "../../migrations")]
async fn a_sweep_goes_past_its_first_page(pool: PgPool) {
    let n = 2 * store::SWEEP_ROWS as usize + 1;
    let many: Vec<Card> = cards(n)
        .into_iter()
        .map(|c| Card { fame: 0.5, ..c })
        .collect();
    let report = store::upsert(&pool, Catalogue::Wikidata, 1, &many, None)
        .await
        .unwrap();
    assert_eq!(report.inserted as usize, n);
    // The next import saw two cards in three (on every page).
    let seen: i64 = sqlx::query_scalar(
        "WITH s AS (UPDATE catalogue_card SET seen_generation=2 WHERE catalogue='wikidata' AND substr(source_id,2)::int % 3 <> 0 RETURNING 1) SELECT count(*) FROM s",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(seen as usize, n - n.div_ceil(3));
    assert!(seen > store::SWEEP_ROWS);
    let removed = store::finish_import(&pool, Catalogue::Wikidata, 2)
        .await
        .unwrap();
    assert_eq!(removed as usize, n - seen as usize);
    assert_eq!(count(&pool, Catalogue::Wikidata).await, seen);
    assert_eq!(state(&pool, Catalogue::Wikidata).await.cards, seen);
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM catalogue_card WHERE catalogue='wikidata' AND substr(source_id,2)::int % 3 = 0",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    // A drop: every page, its progress told per page.
    let mut progress = vec![];
    let dropped = store::drop_catalogue(&pool, Catalogue::Wikidata, |n| progress.push(n))
        .await
        .unwrap();
    assert_eq!(dropped as i64, seen);
    // Two pages of cards and the empty one that ends the walk.
    assert!(progress.len() >= 3, "{progress:?}");
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 0);
}

/// The batch writer: parts of at most `BATCH_ROWS`, one row per source ID (the last wins),
/// refused cards counted and left out, and the count in the state row.
#[sqlx::test(migrations = "../../migrations")]
async fn the_batch_writer_writes_in_bounded_parts(pool: PgPool) {
    let mut many = cards(store::BATCH_ROWS + 5);
    let mut dup = card(1);
    dup.name = "Item one again".into();
    many.push(dup);
    many.push(Card {
        r#type: "NoSuchType".into(),
        ..card(99_999)
    });
    let report = store::upsert(
        &pool,
        Catalogue::Wikidata,
        1,
        &many,
        Some(&json!({"at": 1})),
    )
    .await
    .unwrap();
    assert_eq!(report.inserted, store::BATCH_ROWS as u64 + 5);
    assert_eq!(report.rejected, 1);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(s.cards, store::BATCH_ROWS as i64 + 5);
    assert_eq!(s.cursor, Some(json!({"at": 1})));
    let name: String = sqlx::query_scalar("SELECT name FROM catalogue_card WHERE source_id='Q1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "Item one again");
    // A point is stored as PostGIS.
    let placed = Card {
        point: Some(pinakes_core::model::Point {
            lat: 47.37,
            lon: 8.54,
        }),
        ..card(2)
    };
    let report = store::upsert(&pool, Catalogue::Wikidata, 1, &[placed], None)
        .await
        .unwrap();
    assert_eq!((report.changed, report.inserted), (1, 0));
    let (lon, lat): (f64, f64) =
        sqlx::query_as("SELECT ST_X(point),ST_Y(point) FROM catalogue_card WHERE source_id='Q2'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((lon, lat), (8.54, 47.37));
    // A catalogue whose cards have no places takes none with a point: it has no index for them.
    let point = pinakes_core::model::Point {
        lat: 47.37,
        lon: 8.54,
    };
    let report = store::upsert(
        &pool,
        Catalogue::Software,
        1,
        &[Card {
            source: "npm".into(),
            point: Some(point),
            ..card(3)
        }],
        None,
    )
    .await
    .unwrap();
    assert_eq!((report.inserted, report.rejected), (0, 1));
}

/// The daemon imports a catalogue of a 0.2.0 database in full by itself after the upgrade, though
/// nothing is due. Until that import has finished every old card is there and found, also after it
/// broke off; its end removes the cards it did not read, and the text index follows.
#[sqlx::test(migrations = false)]
async fn an_upgraded_catalogue_is_imported_again_and_keeps_its_old_cards_until_then(pool: PgPool) {
    common::schema_of_020(&pool).await;
    // 25 cards named `before…`, of a second import cut off after ten.
    sqlx::query("INSERT INTO catalogue_card(catalogue,source,source_id,uri,type,name,content_hash,seen_generation) SELECT 'wikidata','wikidata','Q'||n,'https://en.wikipedia.org/wiki/Item_'||n,'Thing','before'||n,sha256(n::text::bytea),CASE WHEN n<10 THEN 2 ELSE 1 END FROM generate_series(0,24) n")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO catalogue_state(catalogue,phase,run,cursor,generation,cards,last_import_at) VALUES('wikidata','import','import','{\"next\":10}',2,25,now())")
        .execute(&pool)
        .await
        .unwrap();
    // The index of the version before, with every old card.
    let index = pinakes_core::search_index::SearchIndex::in_memory();
    index.set_catalogues(&["wikidata"]);
    index.sync(&pool).await.unwrap();

    pinakes_core::migrate(&pool).await.unwrap();
    let mut app = pinakes_core::api::AppState::new(pool.clone(), Config::default()).unwrap();
    app.search_index = index;
    let app = pinakes_core::api::router(app);
    let found = async |name: &str| {
        let page = common::get(&app, &format!("/v1/search?q={name}")).await;
        let mut items = page["items"].as_array().unwrap().iter();
        items.any(|i| i["name"] == name)
    };
    assert!(found("before0").await && found("before24").await);
    let (ctx, _dir) = context(&pool, plenty());
    // The source holds items 5 to 27 now, with identifiers.
    let items = (5..28).map(|n| Card {
        name: format!("after{n}"),
        ids: [("P1".to_owned(), vec![n.to_string()])].into(),
        ..card(n)
    });
    let fixture = Fixture::new(Catalogue::Wikidata, items.collect());
    *fixture.next.lock().unwrap() = None;
    *fixture.fail_after.lock().unwrap() = Some(1);
    run::step(&fixture, &ctx).await.unwrap_err();
    assert_eq!(*fixture.started_from.lock().unwrap(), [None]);
    // Ten cards are the new ones, and no old one is gone: 25 and none of them removed.
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.generation, s.cards), (3, 25));
    assert!(s.import_requested.is_some());
    for name in [
        "before0", "before4", "after5", "after14", "before15", "before24",
    ] {
        assert!(found(name).await, "{name}");
    }
    assert!(!found("before5").await);

    // Taken up and finished: exactly the items read, each with its identifiers.
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.generation, s.cards, s.run), (3, 23, None));
    assert_eq!(s.import_requested, None);
    let (old, with_ids): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE name LIKE 'before%'),count(*) FILTER (WHERE ids<>'{}') FROM catalogue_card",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((old, with_ids), (0, 23));
    for (name, there) in [
        ("before0", false),
        ("before24", false),
        ("after5", true),
        ("after27", true),
    ] {
        assert_eq!(found(name).await, there, "{name}");
    }
    // Nothing is due after it.
    assert!(matches!(
        run::step(&fixture, &ctx).await.unwrap(),
        Next::Wait(_)
    ));
}

/// The daemon's start sets each state row's phase from its switches: `disabled` while off, `idle`
/// again when on, with the run under way and its cursor kept.
#[sqlx::test(migrations = "../../migrations")]
async fn switches_set_the_phase_and_keep_the_run(pool: PgPool) {
    store::ensure_state(&pool, Catalogue::Osm).await.unwrap();
    sqlx::query("UPDATE catalogue_state SET run='import',phase='import',cursor='{\"next\":5}' WHERE catalogue='osm'")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = CataloguesConfig::default();
    config.osm.enabled = false;
    store::sync_switches(&pool, &config).await.unwrap();
    let s = state(&pool, Catalogue::Osm).await;
    assert_eq!(
        (s.phase.as_str(), s.run.as_deref()),
        ("disabled", Some("import"))
    );
    // No row is made for a catalogue that never ran.
    assert!(store::state(&pool, Catalogue::Tranco)
        .await
        .unwrap()
        .is_none());
    store::sync_switches(&pool, &CataloguesConfig::default())
        .await
        .unwrap();
    let s = state(&pool, Catalogue::Osm).await;
    assert_eq!(
        (s.phase.as_str(), s.cursor),
        ("idle", Some(json!({"next": 5})))
    );
    // A step resumes it.
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Fixture::new(
        Catalogue::Osm,
        cards(8)
            .into_iter()
            .map(|c| Card {
                uri: format!("https://www.openstreetmap.org/node/{}", &c.source_id[1..]),
                r#type: "Place".into(),
                ..c
            })
            .collect(),
    );
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    assert_eq!(
        *fixture.started_from.lock().unwrap(),
        [Some(json!({"next": 5}))]
    );
    assert_eq!(count(&pool, Catalogue::Osm).await, 3);
}

/// The metrics: every catalogue's series from the start; cards, the last import and update,
/// the lag and the failed runs from the state rows; the switch from the configuration.
#[sqlx::test(migrations = "../../migrations")]
async fn catalogue_metrics_follow_the_state_and_the_switches(pool: PgPool) {
    let metrics = Metrics::new().unwrap();
    metrics.refresh(&pool).await.unwrap();
    let text = metrics.encode().unwrap();
    for catalogue in Catalogue::ALL {
        for series in [
            "pinakes_catalogue_cards",
            "pinakes_catalogue_enabled",
            "pinakes_catalogue_last_import_timestamp_seconds",
            "pinakes_catalogue_last_update_timestamp_seconds",
            "pinakes_catalogue_update_lag_seconds",
            "pinakes_catalogue_import_errors_total",
        ] {
            assert!(
                text.contains(&format!("{series}{{catalogue=\"{catalogue}\"}} 0")),
                "{series} {catalogue}"
            );
        }
    }
    let mut config = CataloguesConfig::default();
    config.tranco.enabled = false;
    metrics.catalogue_switches(&config);
    store::ensure_state(&pool, Catalogue::Wikidata)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET cards=42,error_count=3,last_import_at=now()-interval '3 days',last_update_at=now()-interval '1 hour',upstream_at=now()-interval '50 hours',position='{\"refused\":\"20261125\"}' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    let metrics2 = Metrics::new().unwrap();
    metrics2.catalogue_switches(&config);
    metrics2.refresh(&pool).await.unwrap();
    let get = |gauge: &prometheus::IntGaugeVec, c: &str| gauge.with_label_values(&[c]).get();
    assert_eq!(get(&metrics2.catalogue_cards, "wikidata"), 42);
    assert_eq!(get(&metrics2.catalogue_enabled, "wikidata"), 1);
    assert_eq!(get(&metrics2.catalogue_enabled, "tranco"), 0);
    // A refusal standing in the position (before any version was applied).
    assert_eq!(get(&metrics2.catalogue_refused, "wikidata"), 1);
    assert_eq!(get(&metrics2.catalogue_refused, "tranco"), 0);
    // One of a trial by hand from another source (`--from`) is not the importer's wait.
    store::ensure_state(&pool, Catalogue::Osm).await.unwrap();
    sqlx::query("UPDATE catalogue_state SET position='{\"version\":\"20261125-001001\",\"refused\":\"20261121-001001\",\"refused_source\":\"/srv/osm/old.osm.pbf\"}' WHERE catalogue='osm'")
        .execute(&pool)
        .await
        .unwrap();
    // Nor one read with another limit than the configured one (bound per catalogue).
    store::ensure_state(&pool, Catalogue::Musicbrainz)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET position='{\"version\":\"20261121-001001\",\"refused\":\"20261125-001001\",\"refused_source\":null,\"refused_limit\":5}' WHERE catalogue='musicbrainz'")
        .execute(&pool)
        .await
        .unwrap();
    let metrics3 = Metrics::new().unwrap();
    metrics3.catalogue_switches(&config);
    metrics3.refresh(&pool).await.unwrap();
    assert_eq!(get(&metrics3.catalogue_refused, "osm"), 0);
    assert_eq!(get(&metrics3.catalogue_refused, "musicbrainz"), 0);
    assert_eq!(get(&metrics3.catalogue_refused, "wikidata"), 1);
    // With that limit configured, it is the importer's wait.
    let mut limited = config.clone();
    limited.musicbrainz.limit = Some(5);
    let metrics5 = Metrics::new().unwrap();
    metrics5.catalogue_switches(&limited);
    metrics5.refresh(&pool).await.unwrap();
    assert_eq!(get(&metrics5.catalogue_refused, "musicbrainz"), 1);
    assert_eq!(get(&metrics5.catalogue_refused, "wikidata"), 1);
    // A file catalogue's refused file, until a newer file is read.
    store::ensure_state(&pool, Catalogue::Podcastindex)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET position='{\"version\":\"a\",\"refused\":\"b\"}' WHERE catalogue='podcastindex'")
        .execute(&pool)
        .await
        .unwrap();
    store::ensure_state(&pool, Catalogue::Software)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET position='{\"crates.io\":{\"version\":\"a\"}}' WHERE catalogue='software'")
        .execute(&pool)
        .await
        .unwrap();
    // Two homepages due, one for an hour.
    sqlx::query("INSERT INTO catalogue_site(host,rank,listed_on,due_at) VALUES ('a.example',1,current_date,now()-interval '1 hour'),('b.example',2,current_date,now()),('c.example',3,current_date,now()+interval '1 day')")
        .execute(&pool)
        .await
        .unwrap();
    let metrics4 = Metrics::new().unwrap();
    metrics4.refresh(&pool).await.unwrap();
    assert_eq!(get(&metrics4.catalogue_refused, "podcastindex"), 1);
    assert_eq!(get(&metrics4.catalogue_refused, "software"), 0);
    assert_eq!(get(&metrics4.catalogue_backlog, "homepages"), 2);
    let age = get(&metrics4.catalogue_backlog_age, "homepages");
    assert!((3600..3700).contains(&age), "{age}");
    // The lag counts from how current the data is, not from the update that finished an hour
    // ago.
    let lag = get(&metrics2.catalogue_lag, "wikidata");
    assert!((50 * 3600..50 * 3600 + 60).contains(&lag), "{lag}");
    let now = chrono::Utc::now().timestamp();
    let import = get(&metrics2.catalogue_import, "wikidata");
    assert!((now - 3 * 86400 - 60..=now - 3 * 86400 + 60).contains(&import));
    assert!(get(&metrics2.catalogue_update, "wikidata") > import);
    assert_eq!(
        metrics2
            .catalogue_errors
            .with_label_values(&["wikidata"])
            .get(),
        3
    );
    // Each catalogue's allowed lag, from the one place it is set.
    for c in Catalogue::ALL {
        assert_eq!(
            get(&metrics2.catalogue_max_lag, c.name()),
            c.max_update_lag().as_secs() as i64,
            "{c}"
        );
    }
    assert_eq!(get(&metrics2.catalogue_max_lag, "openalex"), 100 * 86400);
    // Before its first full import a catalogue has no lag.
    assert_eq!(get(&metrics2.catalogue_lag, "osm"), 0);
}

/// `pinakesd` starts the importers of the catalogues that are on, and none with every catalogue
/// off.
#[test]
fn only_the_importers_of_catalogues_that_are_on_start() {
    let all = || -> Vec<Arc<dyn Importer>> {
        Catalogue::ALL
            .into_iter()
            .map(|c| Arc::new(Fixture::new(c, vec![])) as Arc<dyn Importer>)
            .collect()
    };
    let names = |config: &Config| -> Vec<&str> {
        run::to_start(all(), config)
            .iter()
            .map(|i| i.catalogue().name())
            .collect()
    };
    let mut config = Config::default();
    assert_eq!(names(&config).len(), 9);
    config.catalogues.osm.enabled = false;
    config.catalogues.software.enabled = false;
    config.catalogues.gleif.enabled = false;
    config.catalogues.openfoodfacts.enabled = false;
    assert_eq!(
        names(&config),
        [
            "wikidata",
            "musicbrainz",
            "openalex",
            "podcastindex",
            "tranco"
        ]
    );
    config.catalogues.enabled = false;
    assert!(names(&config).is_empty());
    let started = AtomicUsize::new(names(&config).len());
    assert_eq!(started.load(Ordering::SeqCst), 0);
}

/// A large catalogue's full import cut off by a failure keeps the large-import turn until it
/// finishes: another large import waits though no import runs, unless the cut-off catalogue is
/// switched off.
#[sqlx::test(migrations = "../../migrations")]
async fn a_cut_off_large_import_keeps_its_turn(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let wikidata = Fixture::new(Catalogue::Wikidata, cards(25));
    *wikidata.fail_after.lock().unwrap() = Some(1);
    assert!(run::step(&wikidata, &ctx).await.is_err());
    assert_eq!(
        state(&pool, Catalogue::Wikidata).await.run.as_deref(),
        Some("import")
    );
    let place = |c: Card| Card {
        uri: format!("https://www.openstreetmap.org/node/{}", &c.source_id[1..]),
        r#type: "Place".into(),
        ..c
    };
    let osm = Fixture::new(Catalogue::Osm, cards(3).into_iter().map(place).collect());
    assert_eq!(
        run::step(&osm, &ctx).await.unwrap(),
        Next::Wait(ctx.pace.turn)
    );
    let s = state(&pool, Catalogue::Osm).await;
    assert!(
        s.waiting
            .as_deref()
            .unwrap()
            .starts_with("wikidata's full import is under way"),
        "{:?}",
        s.waiting
    );
    assert_eq!((s.run, s.generation), (None, 0));
    // The wait shows on `/metrics`: OpenStreetMap waits for the turn, Wikidata holds it.
    let metrics = Metrics::new().unwrap();
    metrics.refresh(&pool).await.unwrap();
    let turn = |c: &str| metrics.catalogue_turn.with_label_values(&[c]).get();
    assert_eq!((turn("osm"), turn("wikidata")), (1, 0));
    // The large-import lock is free again: nothing holds the turn but the state row.
    let large = SessionLock::try_take(&pool, pinakes_core::locks::CATALOGUE_LARGE_IMPORT)
        .await
        .unwrap()
        .unwrap();
    large.release().await;
    // Wikidata switched off: its cut-off import no longer holds the turn.
    let mut config = CataloguesConfig::default();
    config.wikidata.enabled = false;
    store::sync_switches(&pool, &config).await.unwrap();
    *osm.next.lock().unwrap() = Some(Run::Import);
    assert_eq!(run::step(&osm, &ctx).await.unwrap(), Next::Again);
    assert_eq!(count(&pool, Catalogue::Osm).await, 3);
    // On again, Wikidata resumes and finishes.
    store::sync_switches(&pool, &CataloguesConfig::default())
        .await
        .unwrap();
    assert_eq!(run::step(&wikidata, &ctx).await.unwrap(), Next::Again);
    assert_eq!(state(&pool, Catalogue::Wikidata).await.cards, 25);
}

/// Two large catalogues whose full imports were both cut off (one switched off and on again
/// while the other ran) do not wait for each other: the first in `Catalogue::ALL` resumes, then
/// the other.
#[sqlx::test(migrations = "../../migrations")]
async fn two_cut_off_large_imports_resume_one_after_the_other(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let place = |c: Card| Card {
        uri: format!("https://www.openstreetmap.org/node/{}", &c.source_id[1..]),
        r#type: "Place".into(),
        ..c
    };
    let wikidata = Fixture::new(Catalogue::Wikidata, cards(25));
    let osm = Fixture::new(Catalogue::Osm, cards(25).into_iter().map(place).collect());
    // Both cut off after a batch: OpenStreetMap's while Wikidata is switched off.
    *wikidata.fail_after.lock().unwrap() = Some(1);
    assert!(run::step(&wikidata, &ctx).await.is_err());
    let mut off = CataloguesConfig::default();
    off.wikidata.enabled = false;
    store::sync_switches(&pool, &off).await.unwrap();
    *osm.fail_after.lock().unwrap() = Some(1);
    assert!(run::step(&osm, &ctx).await.is_err());
    store::sync_switches(&pool, &CataloguesConfig::default())
        .await
        .unwrap();
    for catalogue in [Catalogue::Wikidata, Catalogue::Osm] {
        assert_eq!(state(&pool, catalogue).await.run.as_deref(), Some("import"));
    }
    // OpenStreetMap waits for Wikidata, which goes.
    assert_eq!(
        run::step(&osm, &ctx).await.unwrap(),
        Next::Wait(ctx.pace.turn)
    );
    assert!(state(&pool, Catalogue::Osm)
        .await
        .waiting
        .unwrap()
        .starts_with("wikidata's"));
    assert_eq!(run::step(&wikidata, &ctx).await.unwrap(), Next::Again);
    assert_eq!(run::step(&osm, &ctx).await.unwrap(), Next::Again);
    for catalogue in [Catalogue::Wikidata, Catalogue::Osm] {
        let s = state(&pool, catalogue).await;
        assert_eq!((s.cards, s.run), (25, None), "{catalogue}");
    }
}

/// A row the table's checks refuse is left out alone: the rest of its part is written.
#[sqlx::test(migrations = "../../migrations")]
async fn a_card_the_table_refuses_does_not_stop_its_part(pool: PgPool) {
    // Checked as the table checks it, a card over the details cap never reaches it.
    let mut big = card(3);
    for n in 0..800 {
        big.details.insert(format!("k{n:03}"), json!(1));
    }
    let mut part = cards(5);
    part[3] = big;
    let report = store::upsert(&pool, Catalogue::Wikidata, 1, &part, None)
        .await
        .unwrap();
    assert_eq!((report.inserted, report.rejected), (4, 1));
    // The measure agrees with PostgreSQL's own.
    for value in [
        json!({"a": 1, "b": [1, 2.5, -3], "c": {"d": null, "e": "x\"y\u{e9}\n"}}),
        json!({"big": 1e30, "small": 1.5e-7, "neg": -12345678901234i64}),
        json!([2.0, 0.5, 100.0, 1e-3]),
    ] {
        let printed: i32 = sqlx::query_scalar("SELECT octet_length($1::jsonb::text)")
            .bind(&value)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            pinakes_core::catalogue::jsonb_text_len(&value),
            printed as usize,
            "{value}"
        );
    }
}

/// How current the cards are is what the importer says (a dump's date, the time of the last
/// change applied), and the update lag counts from it: an update that says nothing leaves it
/// where it was. An update can hand over to a full import, which starts in a new generation
/// without marking the data current.
#[sqlx::test(migrations = "../../migrations")]
async fn current_at_follows_upstream_and_an_update_can_ask_for_a_full_import(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let at = |s: &str| s.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
    let fixture = Fixture::new(Catalogue::Wikidata, cards(5));
    *fixture.current.lock().unwrap() = Some(at("2026-11-20T00:00:00Z"));
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    assert_eq!(
        state(&pool, Catalogue::Wikidata).await.upstream_at,
        Some(at("2026-11-20T00:00:00Z"))
    );
    // An update that finds nothing new and says nothing: finished, the data no more current.
    *fixture.current.lock().unwrap() = None;
    *fixture.next.lock().unwrap() = Some(Run::Update);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert!(s.last_update_at.is_some());
    assert_eq!(s.upstream_at, Some(at("2026-11-20T00:00:00Z")));
    let metrics = Metrics::new().unwrap();
    metrics.refresh(&pool).await.unwrap();
    let lag = metrics.catalogue_lag.with_label_values(&["wikidata"]).get();
    let behind = (chrono::Utc::now() - at("2026-11-20T00:00:00Z")).num_seconds();
    assert!((behind - 60..=behind + 60).contains(&lag), "{lag} {behind}");
    // An update that applied changes up to a time: current as of it.
    *fixture.current.lock().unwrap() = Some(at("2026-11-22T00:00:00Z"));
    *fixture.next.lock().unwrap() = Some(Run::Update);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    assert_eq!(
        state(&pool, Catalogue::Wikidata).await.upstream_at,
        Some(at("2026-11-22T00:00:00Z"))
    );
    // An update that can't apply the changes asks for a full import: nothing marked current,
    // the update not counted as finished, no run under way and no generation begun yet.
    let before = state(&pool, Catalogue::Wikidata).await;
    *fixture.current.lock().unwrap() = Some(at("2026-11-25T00:00:00Z"));
    *fixture.update_end.lock().unwrap() =
        UpdateEnd::NeedsImport("the change stream is more than five days behind");
    *fixture.next.lock().unwrap() = Some(Run::Update);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.run.as_deref(), s.phase.as_str()), (None, "idle"));
    assert_eq!(
        s.import_requested.as_deref(),
        Some("the change stream is more than five days behind")
    );
    assert_eq!(s.generation, before.generation);
    assert_eq!(
        (s.upstream_at, s.last_update_at),
        (before.upstream_at, before.last_update_at)
    );
    // The next step runs that import from the start as a new one, without asking the importer.
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(s.import_requested, None);
    assert_eq!(fixture.started_from.lock().unwrap().last(), Some(&None));
    assert_eq!((s.run, s.generation, s.cards), (None, 2, 5));
    assert_eq!(s.upstream_at, Some(at("2026-11-25T00:00:00Z")));
    // A full import that says nothing is current as of its end.
    *fixture.current.lock().unwrap() = None;
    *fixture.next.lock().unwrap() = Some(Run::Import);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let current = state(&pool, Catalogue::Wikidata).await.upstream_at.unwrap();
    assert!((chrono::Utc::now() - current).num_seconds() < 60);
}

/// A run whose catalogue lock's session ends (an administrator, a database restart) is cut off;
/// the task logs it, writes nothing to the state row (another daemon may hold the lock by
/// then), takes the lock again and resumes from the cursor.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_that_loses_its_lock_stops_and_resumes(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    let mut fixture = Fixture::new(Catalogue::Wikidata, cards(25));
    let gate = Arc::new(Notify::new());
    fixture.gate = Some(gate.clone());
    let fixture = Arc::new(fixture);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    tokio::time::timeout(DEADLINE, fixture.entered.notified())
        .await
        .unwrap();
    // End the session that holds the catalogue's lock.
    let ended: bool = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype='advisory' AND granted AND objid=($1::bigint)::oid AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .bind(Catalogue::Wikidata.lock_key())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(ended);
    // The task takes the lock again and resumes from the cursor.
    until("the resumed run", || async {
        fixture.started_from.lock().unwrap().len() == 2
    })
    .await;
    // Nothing was written to the state row about the lost lock: it may be another daemon's.
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.error_count, s.last_error), (0, None));
    // Let the resumed run past its first batch.
    gate.notify_one();
    until("the resumed import", || async {
        state(&pool, Catalogue::Wikidata)
            .await
            .last_import_at
            .is_some()
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(
        fixture.started_from.lock().unwrap()[..2],
        [None, Some(json!({"next": 10}))]
    );
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.cards, s.error_count, s.phase.as_str()), (25, 0, "idle"));
}

/// A run that fails after the session of its catalogue lock ended (a database restart ends every
/// session), before the lock's watch saw it, is a lost lock: logged only, nothing written to the
/// state row (another daemon may hold the lock and the row by then), and the run resumes from its
/// cursor once the lock is taken again.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_that_fails_after_its_lock_went_records_nothing(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (mut ctx, _dir) = context(&pool, plenty());
    // The watch checks only every 30 s: the failure comes first.
    ctx.pace.lock_check = Duration::from_secs(30);
    let mut fixture = Fixture::new(Catalogue::Wikidata, cards(25));
    let gate = Arc::new(Notify::new());
    fixture.gate = Some(gate.clone());
    fixture.fail_at_gate.store(true, Ordering::SeqCst);
    let fixture = Arc::new(fixture);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    tokio::time::timeout(DEADLINE, fixture.entered.notified())
        .await
        .unwrap();
    let ended: bool = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid, 5000) FROM pg_locks WHERE locktype='advisory' AND granted AND objid=($1::bigint)::oid AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .bind(Catalogue::Wikidata.lock_key())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(ended);
    // The run fails now, with its catalogue lock gone.
    gate.notify_one();
    until("the resumed run", || async {
        fixture.started_from.lock().unwrap().len() == 2
    })
    .await;
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.error_count, s.last_error), (0, None));
    gate.notify_one();
    until("the resumed import", || async {
        state(&pool, Catalogue::Wikidata)
            .await
            .last_import_at
            .is_some()
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(
        fixture.started_from.lock().unwrap()[..2],
        [None, Some(json!({"next": 10}))]
    );
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.cards, s.error_count, s.phase.as_str()), (25, 0, "idle"));
}

/// An importer that panics fails its run (`panic`), recorded like any failure: the task goes on
/// and the run is tried again.
#[sqlx::test(migrations = "../../migrations")]
async fn a_panicking_importer_is_a_failed_run(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Fixture::new(
        Catalogue::Tranco,
        cards(3)
            .into_iter()
            .map(|c| Card {
                uri: format!("https://{}.example/", c.source_id.to_lowercase()),
                r#type: "WebSite".into(),
                ..c
            })
            .collect(),
    );
    fixture.panic_once.store(true, Ordering::SeqCst);
    let fixture = Arc::new(fixture);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    until("the import after the panic", || async {
        store::state(&pool, Catalogue::Tranco)
            .await
            .unwrap()
            .is_some_and(|s| s.last_import_at.is_some())
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    let s = state(&pool, Catalogue::Tranco).await;
    assert_eq!((s.error_count, s.last_error.as_deref()), (1, Some("panic")));
    assert_eq!(s.cards, 3);
}

/// A failure is stored and logged by its class: an importer's error text never reaches
/// `last_error`.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failure_is_stored_by_its_class(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Fixture::new(Catalogue::Tranco, vec![]);
    *fixture.items.lock().unwrap() = cards(25)
        .into_iter()
        .map(|c| Card {
            uri: format!("https://{}.example/", c.source_id.to_lowercase()),
            r#type: "WebSite".into(),
            ..c
        })
        .collect();
    *fixture.fail_after.lock().unwrap() = Some(1);
    let fixture = Arc::new(fixture);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    until("the failure recorded", || async {
        store::state(&pool, Catalogue::Tranco)
            .await
            .unwrap()
            .is_some_and(|s| s.error_count == 1)
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    let s = state(&pool, Catalogue::Tranco).await;
    // The fixture's error text ("the fixture dump broke off") stands for an upstream's.
    assert_eq!(s.last_error.as_deref(), Some("unclassified"));
}

/// An update's hand-over to a full import waits for the large-import turn as a new import does:
/// while another large catalogue's cut-off import holds the turn, the requested import does not
/// start (no pile-up of temporary files) and holds no turn itself, so the cut-off import resumes
/// and finishes (no deadlock); then the requested import runs.
#[sqlx::test(migrations = "../../migrations")]
async fn a_hand_over_to_a_full_import_waits_for_the_large_import_turn(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let place = |c: Card| Card {
        uri: format!("https://www.openstreetmap.org/node/{}", &c.source_id[1..]),
        r#type: "Place".into(),
        ..c
    };
    // Wikidata imported once; OpenStreetMap's import cut off after a batch.
    let wikidata = Fixture::new(Catalogue::Wikidata, cards(5));
    assert_eq!(run::step(&wikidata, &ctx).await.unwrap(), Next::Again);
    let osm = Fixture::new(Catalogue::Osm, cards(25).into_iter().map(place).collect());
    *osm.fail_after.lock().unwrap() = Some(1);
    assert!(run::step(&osm, &ctx).await.is_err());
    assert_eq!(
        state(&pool, Catalogue::Osm).await.run.as_deref(),
        Some("import")
    );
    // Wikidata's update hands over to a full import.
    *wikidata.update_end.lock().unwrap() = UpdateEnd::NeedsImport("the change stream is gone");
    *wikidata.next.lock().unwrap() = Some(Run::Update);
    assert_eq!(run::step(&wikidata, &ctx).await.unwrap(), Next::Again);
    let generation = state(&pool, Catalogue::Wikidata).await.generation;
    // It waits for OpenStreetMap's cut-off import, though Wikidata comes first in the order.
    assert_eq!(
        run::step(&wikidata, &ctx).await.unwrap(),
        Next::Wait(ctx.pace.turn)
    );
    let s = state(&pool, Catalogue::Wikidata).await;
    assert!(s.waiting.unwrap().starts_with("osm's full import"));
    assert_eq!((s.run, s.generation), (None, generation));
    assert_eq!(wikidata.started_from.lock().unwrap().len(), 2);
    // OpenStreetMap resumes and finishes: the waiting hand-over holds no turn.
    assert_eq!(run::step(&osm, &ctx).await.unwrap(), Next::Again);
    assert_eq!(state(&pool, Catalogue::Osm).await.cards, 25);
    // Then Wikidata's requested import runs, in a new generation.
    assert_eq!(run::step(&wikidata, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(
        (s.generation, s.import_requested, s.run),
        (generation + 1, None, None)
    );
    assert_eq!(wikidata.started_from.lock().unwrap().len(), 3);
}

/// Property: `jsonb_text_len` is exactly the length of PostgreSQL's own text of the value, on
/// random values (nested objects and arrays, strings with escapes, non-ASCII and control
/// characters, integers, floats with and without exponents, negative zero), so the details cap
/// is the table's.
#[sqlx::test(migrations = "../../migrations")]
async fn jsonb_text_len_is_postgresql_s_length(pool: PgPool) {
    struct Gen(u64);
    impl Gen {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn text(&mut self) -> String {
            const CHARS: &[char] = &[
                'a', 'Z', '0', ' ', '"', '\\', '/', '\n', '\t', '\u{1}', '\u{1f}', 'é', '東', '😀',
                '\u{2028}',
            ];
            (0..self.below(8))
                .map(|_| CHARS[self.below(CHARS.len() as u64) as usize])
                .collect()
        }
        fn number(&mut self) -> serde_json::Value {
            let f = [
                2.0, -0.0, 0.0, 0.5, -12.25, 1e30, 1.5e-7, 1e-3, 123456.789, 1e16, -7e21, 3.0e300,
            ][self.below(12) as usize];
            match self.below(3) {
                0 => json!(self.next() as i64 >> self.below(60)),
                1 => json!(self.next()),
                _ => json!(f),
            }
        }
        fn value(&mut self, depth: u32) -> serde_json::Value {
            match if depth == 0 {
                self.below(4)
            } else {
                self.below(6)
            } {
                0 => serde_json::Value::Null,
                1 => json!(self.below(2) == 0),
                2 => self.number(),
                3 => json!(self.text()),
                4 => serde_json::Value::Array(
                    (0..self.below(4)).map(|_| self.value(depth - 1)).collect(),
                ),
                _ => serde_json::Value::Object(
                    (0..self.below(4))
                        .map(|_| (self.text(), self.value(depth - 1)))
                        .collect(),
                ),
            }
        }
    }
    let mut gen = Gen(0x1234_5678_9abc_def1);
    for _ in 0..500 {
        let value = gen.value(3);
        let printed: i32 = sqlx::query_scalar("SELECT octet_length($1::jsonb::text)")
            .bind(&value)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            pinakes_core::catalogue::jsonb_text_len(&value),
            printed as usize,
            "{value}"
        );
    }
}

/// A catalogue on without `http.contact` starts no importer, and says so: `waiting` in its state
/// row (`catalogue status`, in its own words: `run::contact_needs`) and
/// `pinakes_catalogue_needs_contact`; with a contact, or off, neither. A catalogue without an
/// importer gets neither.
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalogue_without_its_contact_says_why_it_waits(pool: PgPool) {
    let mut config = pinakes_core::config::Config::default();
    assert!(config.egress.contact.is_empty());
    assert!(run::importers(&config, &common::offline_egress(Default::default())).is_empty());
    run::note_unstarted(&pool, &config).await.unwrap();
    let notes = run::contact_needs(&config);
    let note = |c: Catalogue| notes.iter().find(|n| n.0 == c).map(|n| n.2);
    // One text for every catalogue.
    assert!(notes.iter().all(|n| n.2 == run::NEEDS_CONTACT));
    let waiting = |c: Catalogue| {
        let pool = pool.clone();
        async move { store::state(&pool, c).await.unwrap().map(|s| s.waiting) }
    };
    // Every catalogue has an importer, and each needs the contact.
    for c in Catalogue::ALL {
        assert_eq!(waiting(c).await, Some(note(c).map(str::to_owned)), "{c}");
    }
    let state = store::state(&pool, Catalogue::Musicbrainz)
        .await
        .unwrap()
        .unwrap();
    let table = store::status_table(&config.catalogues, std::slice::from_ref(&state));
    assert!(table.contains("needs http.contact"), "{table}");
    let needs = |m: &Metrics, c: Catalogue| {
        m.catalogue_needs_contact
            .with_label_values(&[c.name()])
            .get()
    };
    let metrics = Metrics::new().unwrap();
    metrics.catalogue_contact(&config);
    for c in Catalogue::ALL {
        assert_eq!(needs(&metrics, c), 1, "{c}");
    }
    config.egress.contact = "ops@example.org".into();
    let metrics = Metrics::new().unwrap();
    metrics.catalogue_contact(&config);
    for c in Catalogue::ALL {
        assert_eq!(needs(&metrics, c), 0, "{c}");
    }
    // Started with its contact, the note goes; another `waiting` stays.
    run::note_unstarted(&pool, &config).await.unwrap();
    for c in Catalogue::ALL {
        assert_eq!(waiting(c).await, Some(None), "{c}");
    }
    sqlx::query(
        "UPDATE catalogue_state SET waiting='free disk 1.0 GB' WHERE catalogue='musicbrainz'",
    )
    .execute(&pool)
    .await
    .unwrap();
    run::note_unstarted(&pool, &config).await.unwrap();
    assert_eq!(
        waiting(Catalogue::Musicbrainz).await.flatten().as_deref(),
        Some("free disk 1.0 GB")
    );
    // Without the contact again, but one catalogue off, then all of them: no note, no gauge.
    config.egress.contact.clear();
    config.catalogues.musicbrainz.enabled = false;
    run::note_unstarted(&pool, &config).await.unwrap();
    let metrics = Metrics::new().unwrap();
    metrics.catalogue_contact(&config);
    assert_eq!(needs(&metrics, Catalogue::Musicbrainz), 0);
    for c in Catalogue::ALL
        .into_iter()
        .filter(|c| *c != Catalogue::Musicbrainz)
    {
        assert_eq!(needs(&metrics, c), 1, "{c}");
    }
    config.catalogues.enabled = false;
    run::note_unstarted(&pool, &config).await.unwrap();
    for c in Catalogue::ALL {
        assert_ne!(waiting(c).await.flatten().as_deref(), note(c), "{c}");
    }
    let metrics = Metrics::new().unwrap();
    metrics.catalogue_contact(&config);
    for c in Catalogue::ALL {
        assert_eq!(needs(&metrics, c), 0, "{c}");
    }
}

/// A failure the importer meets once the catalogue lock's session has ended too (a database
/// restart ends every session, and the large-import turn's watch may see it first) is not written
/// to the state row, which may be another daemon's by then: only logged, as a lost lock is. The
/// task takes the lock again and resumes from the cursor.
#[sqlx::test(migrations = "../../migrations")]
async fn a_failure_after_the_catalogue_lock_is_gone_is_not_recorded(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (mut ctx, _dir) = context(&pool, plenty());
    // The lock's own watch checks rarely here: the failure comes first.
    ctx.pace.lock_check = Duration::from_secs(30);
    let mut fixture = Fixture::new(Catalogue::Wikidata, cards(25));
    let gate = Arc::new(Notify::new());
    fixture.gate = Some(gate.clone());
    *fixture.fail_after.lock().unwrap() = Some(1);
    let fixture = Arc::new(fixture);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    tokio::time::timeout(DEADLINE, fixture.entered.notified())
        .await
        .unwrap();
    let ended: bool = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype='advisory' AND granted AND objid=($1::bigint)::oid AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .bind(Catalogue::Wikidata.lock_key())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(ended);
    // The importer now fails (the dump breaks off), with the lock already gone.
    gate.notify_one();
    until("the resumed run", || async {
        fixture.started_from.lock().unwrap().len() == 2
    })
    .await;
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.error_count, s.last_error), (0, None));
    gate.notify_one();
    until("the resumed import", || async {
        state(&pool, Catalogue::Wikidata)
            .await
            .last_import_at
            .is_some()
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.cards, s.error_count), (25, 0));
}

/// The backend that holds `catalogue`'s lock, if one does.
async fn lock_holder(pool: &PgPool, catalogue: Catalogue) -> Option<i32> {
    sqlx::query_scalar(
        "SELECT pid FROM pg_locks WHERE locktype='advisory' AND granted AND objid=($1::bigint)::oid AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
    )
    .bind(catalogue.lock_key())
    .fetch_optional(pool)
    .await
    .unwrap()
}
/// End the session that holds `catalogue`'s lock (as a database restart does).
async fn end_lock_session(pool: &PgPool, catalogue: Catalogue) {
    let pid = lock_holder(pool, catalogue).await.expect("a lock holder");
    let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(pid)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(ended);
}

/// The catalogue lock is watched between steps too: an importer whose lock's session ends while
/// it waits for its next run takes the lock again then, without running before its time, so a
/// `catalogue drop` can't take a lock the daemon believes it holds.
#[sqlx::test(migrations = "../../migrations")]
async fn an_importer_that_loses_its_lock_while_it_waits_takes_it_again(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    // After its import nothing is due for an hour.
    let fixture = Arc::new(Fixture::new(Catalogue::Wikidata, cards(5)));
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    until("the import", || async {
        store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .is_some_and(|s| s.last_import_at.is_some() && s.phase == "idle")
    })
    .await;
    // The task has planned its next step (an hour away) and waits.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before = lock_holder(&pool, Catalogue::Wikidata)
        .await
        .expect("the task holds its lock while it waits");
    end_lock_session(&pool, Catalogue::Wikidata).await;
    until("the lock taken again", || async {
        lock_holder(&pool, Catalogue::Wikidata)
            .await
            .is_some_and(|pid| pid != before)
    })
    .await;
    // Nothing ran meanwhile, and nothing was recorded.
    assert_eq!(fixture.started_from.lock().unwrap().len(), 1);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.error_count, s.last_error, s.cards), (0, None, 5));
    stop.send(true).unwrap();
    task.await.unwrap();
}

/// When the first try to take a lost lock again finds it held (Postgres handing the lock to a
/// queued waiter, or ending the old session a moment later), the task keeps trying every
/// `pace.turn` while it waits, without running before its time.
#[sqlx::test(migrations = "../../migrations")]
async fn an_importer_whose_first_retake_finds_its_lock_held_keeps_trying(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    // After its import nothing is due for an hour.
    let fixture = Arc::new(Fixture::new(Catalogue::Wikidata, cards(5)));
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    until("the import", || async {
        store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .is_some_and(|s| s.last_import_at.is_some() && s.phase == "idle")
    })
    .await;
    // The task has planned its next step (an hour away) and waits.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before = lock_holder(&pool, Catalogue::Wikidata)
        .await
        .expect("the task holds its lock while it waits");
    let key = Catalogue::Wikidata.lock_key();
    let mut waiter = pool.acquire().await.unwrap().detach();
    let waiter_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut waiter)
        .await
        .unwrap();
    let acquired = tokio::spawn(async move {
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(key)
            .execute(&mut waiter)
            .await
            .unwrap();
        waiter
    });
    until("the blocking lock to queue", || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted AND pid=$2 AND objid=($1::bigint)::oid AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))",
        )
        .bind(key)
        .bind(waiter_pid)
        .fetch_one(&pool)
        .await
        .unwrap()
    })
    .await;
    end_lock_session(&pool, Catalogue::Wikidata).await;
    let mut waiter = tokio::time::timeout(DEADLINE, acquired)
        .await
        .unwrap()
        .unwrap();
    // Hold the lock long enough that the task has surely noticed the loss and tried once.
    tokio::time::sleep(ctx.pace.lock_check * 4).await;
    let unlocked: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .fetch_one(&mut waiter)
        .await
        .unwrap();
    assert!(unlocked);
    let _ = sqlx::Connection::close(waiter).await;
    until("the lock taken again", || async {
        lock_holder(&pool, Catalogue::Wikidata)
            .await
            .is_some_and(|pid| pid != before && pid != waiter_pid)
    })
    .await;
    // Nothing ran meanwhile, and nothing was recorded.
    assert_eq!(fixture.started_from.lock().unwrap().len(), 1);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.error_count, s.last_error, s.cards), (0, None, 5));
    stop.send(true).unwrap();
    task.await.unwrap();
}

/// A run by hand (`run_once`, `pinakesd catalogue import`) that fails once its catalogue lock's
/// session has ended records nothing in the state row (another daemon may hold the row by then):
/// it says the lock was lost, and the run resumes from its cursor at the next import.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_by_hand_that_fails_after_its_lock_went_records_nothing(pool: PgPool) {
    let (mut ctx, _dir) = context(&pool, plenty());
    // The lock's watch checks rarely here: the failure comes first.
    ctx.pace.lock_check = Duration::from_secs(30);
    let mut fixture = Fixture::new(Catalogue::Wikidata, cards(25));
    let gate = Arc::new(Notify::new());
    fixture.gate = Some(gate.clone());
    fixture.fail_at_gate.store(true, Ordering::SeqCst);
    let fixture = Arc::new(fixture);
    let once = tokio::spawn({
        let (fixture, ctx) = (fixture.clone(), ctx.clone());
        async move { run::run_once(fixture, &ctx, Run::Import, |_| {}).await }
    });
    tokio::time::timeout(DEADLINE, fixture.entered.notified())
        .await
        .unwrap();
    end_lock_session(&pool, Catalogue::Wikidata).await;
    // The run fails now, with its catalogue lock gone.
    gate.notify_one();
    let err = tokio::time::timeout(DEADLINE, once)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(err.contains("was lost"), "{err}");
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.error_count, s.last_error), (0, None));
    assert_eq!(s.cursor, Some(json!({"next": 10})));
}

/// `pinakes_catalogue_waiting_seconds{catalogue,reason}` counts how long an importer's task has
/// waited for one reason: free disk (`disk`), the large-import turn (`turn`). It goes back to 0
/// once the task runs, and stays 0 for the reasons it does not wait for. The wait's start is
/// kept with the state row: a task started again (a daemon restart) counts from it, and it is
/// gone once the wait is over.
#[sqlx::test(migrations = "../../migrations")]
async fn the_waiting_gauge_counts_how_long_a_task_waits(pool: PgPool) {
    use pinakes_core::telemetry::catalogue_waiting_seconds as waited;
    let _tasks = TASKS.lock().await;
    let free = Arc::new(AtomicU64::new(0));
    let (ctx, _dir) = context(&pool, free.clone());
    let turn = SessionLock::try_take(&pool, pinakes_core::locks::CATALOGUE_LARGE_IMPORT)
        .await
        .unwrap()
        .unwrap();
    let podcasts = Fixture::new(Catalogue::Podcastindex, cards(5));
    let works = Fixture::new(Catalogue::Openalex, cards(5));
    for waits in [&podcasts, &works] {
        waits.import_until_done.store(true, Ordering::SeqCst);
    }
    let (podcasts, works) = (Arc::new(podcasts), Arc::new(works));
    let (stop_podcasts, shutdown) = watch::channel(false);
    let podcasts_task = tokio::spawn(run::run(podcasts.clone(), ctx.clone(), shutdown));
    let (stop_works, shutdown) = watch::channel(false);
    let works_task = tokio::spawn(run::run(works.clone(), ctx.clone(), shutdown));
    until("a second of waiting", || async {
        waited("podcastindex", "disk") >= 1 && waited("openalex", "turn") >= 1
    })
    .await;
    for (catalogue, reason) in [
        ("podcastindex", "turn"),
        ("podcastindex", "other"),
        ("openalex", "disk"),
        ("openalex", "other"),
    ] {
        assert_eq!(waited(catalogue, reason), 0, "{catalogue} {reason}");
    }
    let disk = waited("podcastindex", "disk");
    until("the wait to grow", || async {
        waited("podcastindex", "disk") > disk
    })
    .await;
    // The importers never see the wait's start in the state.
    assert_eq!(state(&pool, Catalogue::Openalex).await.position, None);
    // OpenAlex's task stops, as a daemon does, eight days into its wait; started again, it counts
    // from the wait's start.
    stop_works.send(true).unwrap();
    works_task.await.unwrap();
    sqlx::query("UPDATE catalogue_state SET position=jsonb_set(position,'{waiting_since,at}',to_jsonb(now()-interval '8 days')) WHERE catalogue='openalex'")
        .execute(&pool)
        .await
        .unwrap();
    pinakes_core::telemetry::catalogue_waiting("openalex", "turn", 0);
    let (stop_works, shutdown) = watch::channel(false);
    let works_task = tokio::spawn(run::run(works.clone(), ctx.clone(), shutdown));
    until("the stored wait", || async {
        waited("openalex", "turn") >= 8 * 86400
    })
    .await;
    // Room on the disk: Podcast Index runs; OpenAlex still waits for the turn.
    free.store(u64::MAX, Ordering::SeqCst);
    until("the podcast import", || async {
        store::state(&pool, Catalogue::Podcastindex)
            .await
            .unwrap()
            .is_some_and(|s| s.last_import_at.is_some())
    })
    .await;
    until("the disk wait over", || async {
        waited("podcastindex", "disk") == 0
    })
    .await;
    assert!(waited("openalex", "turn") >= 8 * 86400);
    turn.release().await;
    until("the works import", || async {
        store::state(&pool, Catalogue::Openalex)
            .await
            .unwrap()
            .is_some_and(|s| s.last_import_at.is_some())
    })
    .await;
    until("the turn wait over", || async {
        waited("openalex", "turn") == 0
    })
    .await;
    stop_podcasts.send(true).unwrap();
    stop_works.send(true).unwrap();
    podcasts_task.await.unwrap();
    works_task.await.unwrap();
    // No wait's start is left in either row.
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM catalogue_state WHERE position ? 'waiting_since'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}

/// A wait kept from before (here a week of free-disk waits) and a run that starts.
async fn a_stored_wait_then_a_run(pool: &PgPool) -> (Arc<Fixture>, Arc<Notify>, Context, TempDir) {
    let (ctx, dir) = context(pool, plenty());
    store::ensure_state(pool, Catalogue::Podcastindex)
        .await
        .unwrap();
    sqlx::query("UPDATE catalogue_state SET position=jsonb_build_object('waiting_since',jsonb_build_object('reason','disk','at',now()-interval '7 days')) WHERE catalogue='podcastindex'")
        .execute(pool)
        .await
        .unwrap();
    let mut fixture = Fixture::new(Catalogue::Podcastindex, cards(25));
    let gate = Arc::new(Notify::new());
    fixture.gate = Some(gate.clone());
    fixture.fail_at_gate.store(true, Ordering::SeqCst);
    (Arc::new(fixture), gate, ctx, dir)
}

/// A run that starts ends the wait before it: while it runs, the waiting gauge shows no wait,
/// whatever the last step showed.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_that_starts_shows_no_wait(pool: PgPool) {
    use pinakes_core::telemetry::{catalogue_waiting, catalogue_waiting_seconds as waited};
    let _tasks = TASKS.lock().await;
    let (fixture, gate, ctx, _dir) = a_stored_wait_then_a_run(&pool).await;
    catalogue_waiting("podcastindex", "disk", 7 * 86400);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    tokio::time::timeout(DEADLINE, fixture.entered.notified())
        .await
        .unwrap();
    assert_eq!(waited("podcastindex", "disk"), 0);
    gate.notify_one();
    stop.send(true).unwrap();
    task.await.unwrap();
}

/// A run that starts removes the wait kept before it: one that then fails (and is tried again)
/// shows no wait, not the age of the wait before the run.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_that_starts_and_fails_leaves_no_stale_wait(pool: PgPool) {
    use pinakes_core::telemetry::catalogue_waiting_seconds as waited;
    let _tasks = TASKS.lock().await;
    let (fixture, gate, ctx, _dir) = a_stored_wait_then_a_run(&pool).await;
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    tokio::time::timeout(DEADLINE, fixture.entered.notified())
        .await
        .unwrap();
    gate.notify_one();
    until("the failed run", || async {
        state(&pool, Catalogue::Podcastindex).await.error_count == 1
    })
    .await;
    // The task has shown the failed step.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(waited("podcastindex", "disk"), 0);
    let left: bool = sqlx::query_scalar(
        "SELECT coalesce(position ? 'waiting_since',false) FROM catalogue_state WHERE catalogue='podcastindex'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!left);
    stop.send(true).unwrap();
    task.await.unwrap();
}

/// A run by hand that waits (here for free disk) watches its lock while it waits and checks it
/// before each step: once the lock's session has ended, it stops and says the lock was lost
/// instead of stepping on, and runs nothing more.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_by_hand_that_waits_stops_once_its_lock_is_lost(pool: PgPool) {
    let free = Arc::new(AtomicU64::new(0));
    let (ctx, _dir) = context(&pool, free.clone());
    let fixture = Fixture::new(Catalogue::Wikidata, cards(5));
    fixture.import_until_done.store(true, Ordering::SeqCst);
    let fixture = Arc::new(fixture);
    let once = tokio::spawn({
        let (fixture, ctx) = (fixture.clone(), ctx.clone());
        async move { run::run_once(fixture, &ctx, Run::Import, |_| {}).await }
    });
    until("the disk wait", || async {
        store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .is_some_and(|s| s.waiting.is_some())
    })
    .await;
    end_lock_session(&pool, Catalogue::Wikidata).await;
    let err = tokio::time::timeout(DEADLINE, once)
        .await
        .expect("the run stops once its lock is lost")
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(err.contains("was lost"), "{err}");
    assert!(fixture.started_from.lock().unwrap().is_empty());
}

/// What a run by hand does first (`catalogue import wikidata --update --since` moves the
/// position) runs under the catalogue's lock, and the run after it under the same lock, never let
/// go in between: no daemon can take the catalogue between the two. A first step that fails runs
/// nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn a_run_by_hand_does_its_first_step_under_its_own_lock(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Arc::new(Fixture::new(Catalogue::Wikidata, cards(5)));
    let failing = async { Err(anyhow::anyhow!("the position does not move")) };
    let err = run::run_once_with(fixture.clone(), &ctx, Run::Import, false, failing, |_| {})
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not move"), "{err}");
    assert!(fixture.started_from.lock().unwrap().is_empty());
    assert!(lock_holder(&pool, Catalogue::Wikidata).await.is_none());
    let first_holder = Arc::new(Mutex::new(None));
    let first = {
        let (pool, holder) = (pool.clone(), first_holder.clone());
        async move {
            // Another process (a daemon's task, a drop) can't take the lock now.
            anyhow::ensure!(
                SessionLock::try_take(&pool, Catalogue::Wikidata.lock_key())
                    .await?
                    .is_none(),
                "the lock is free during the first step"
            );
            *holder.lock().unwrap() = lock_holder(&pool, Catalogue::Wikidata).await;
            Ok(())
        }
    };
    let (state, _) = run::run_once_with(fixture.clone(), &ctx, Run::Import, false, first, |_| {})
        .await
        .unwrap();
    assert_eq!(state.cards, 5);
    let first = first_holder.lock().unwrap().expect("a lock holder");
    assert_eq!(fixture.lock_holders.lock().unwrap()[..], [Some(first)]);
}

/// A full import that reads under half the cards the catalogue holds (a dump cut at a clean
/// boundary, an empty answer) removes nothing: it fails (`shrunk`) with its cursor kept, and the
/// next try fails again. It goes through when the importer says the drop is expected, when the
/// import's scope (here Wikidata's `limit`) is another than the last finished import's, or when the
/// operator allows it after a `shrunk` failure (until any other failure).
#[sqlx::test(migrations = "../../migrations")]
async fn a_full_import_that_reads_under_half_the_cards_removes_nothing(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Fixture::new(Catalogue::Wikidata, cards(25));
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(s.scope, Some(json!({"limit": null})));
    let removed = pinakes_core::telemetry::catalogue_cards_counted("wikidata", "removed");
    // The dump now holds 12 of the 25 (just under half).
    fixture.items.lock().unwrap().truncate(12);
    for _ in 0..2 {
        *fixture.next.lock().unwrap() = Some(Run::Import);
        let failed = run::step(&fixture, &ctx).await.unwrap_err();
        assert_eq!(pinakes_core::catalogue::failure::shown(&failed), "shrunk");
        assert_eq!(count(&pool, Catalogue::Wikidata).await, 25);
        let s = state(&pool, Catalogue::Wikidata).await;
        assert_eq!((s.run.as_deref(), s.cards), (Some("import"), 25));
        assert!(s.cursor.is_some(), "the cursor is kept");
    }
    // The run resumes with a 13th card: 13 of 25 is not under half, and the rest is removed.
    let again = Fixture::new(Catalogue::Wikidata, cards(13));
    assert_eq!(run::step(&again, &ctx).await.unwrap(), Next::Again);
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 13);
    // The importer says the drop is expected: 3 of 13 goes through.
    let fewer = Fixture::new(Catalogue::Wikidata, cards(3));
    fewer.expect_shrink.store(true, Ordering::SeqCst);
    assert_eq!(run::step(&fewer, &ctx).await.unwrap(), Next::Again);
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 3);
    assert!(
        pinakes_core::telemetry::catalogue_cards_counted("wikidata", "removed") >= removed + 22
    );
    // Another scope (a `limit` now): 1 of 3 goes through too, and the new scope is kept.
    let mut config = (*ctx.config).clone();
    config.catalogues.wikidata.limit = Some(3);
    let limited = Context {
        config: Arc::new(config),
        ..ctx.clone()
    };
    let three = Fixture::new(Catalogue::Wikidata, cards(3));
    assert_eq!(run::step(&three, &limited).await.unwrap(), Next::Again);
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 3);
    assert_eq!(
        state(&pool, Catalogue::Wikidata).await.scope,
        Some(json!({"limit": 3}))
    );
    // A wider scope (no `limit` again) is no reason: an import reading one of the three fails
    // again.
    let none = Fixture::new(Catalogue::Wikidata, cards(1));
    assert_eq!(
        pinakes_core::catalogue::failure::shown(&run::step(&none, &ctx).await.unwrap_err()),
        "shrunk"
    );
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 3);
    // The operator lets it through, once, and only a run whose last failure was `shrunk` (the run
    // loop records it).
    let allow = || store::allow_shrink(&pool, Catalogue::Wikidata);
    assert_eq!(allow().await.unwrap(), store::Allowance::NotShrunk);
    assert!(!state(&pool, Catalogue::Wikidata).await.shrink_allowed);
    run::record_failure(&pool, Catalogue::Wikidata, "shrunk")
        .await
        .unwrap();
    assert_eq!(allow().await.unwrap(), store::Allowance::Allowed);
    assert!(state(&pool, Catalogue::Wikidata).await.shrink_allowed);
    // Any failure after it takes the allowance back: the next try is checked again.
    run::record_failure(&pool, Catalogue::Wikidata, "network")
        .await
        .unwrap();
    assert!(!state(&pool, Catalogue::Wikidata).await.shrink_allowed);
    assert_eq!(allow().await.unwrap(), store::Allowance::NotShrunk);
    assert_eq!(
        pinakes_core::catalogue::failure::shown(&run::step(&none, &ctx).await.unwrap_err()),
        "shrunk"
    );
    run::record_failure(&pool, Catalogue::Wikidata, "shrunk")
        .await
        .unwrap();
    assert_eq!(allow().await.unwrap(), store::Allowance::Allowed);
    // A second call while the allowed try runs (its phase is `import` then) keeps the allowance:
    // it answers as allowed and the try goes through.
    sqlx::query("UPDATE catalogue_state SET phase='import' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(allow().await.unwrap(), store::Allowance::Allowed);
    assert!(state(&pool, Catalogue::Wikidata).await.shrink_allowed);
    assert_eq!(run::step(&none, &ctx).await.unwrap(), Next::Again);
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 1);
    let s = state(&pool, Catalogue::Wikidata).await;
    assert!(!s.shrink_allowed, "cleared by the import it let through");
    assert_eq!(allow().await.unwrap(), store::Allowance::NotShrunk);
    // Its `shrunk` stays the last error shown; a later full import under way has not failed, so
    // nothing is allowed to it.
    assert_eq!(s.last_error.as_deref(), Some("shrunk"));
    sqlx::query(
        "UPDATE catalogue_state SET run='import',phase='import' WHERE catalogue='wikidata'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(allow().await.unwrap(), store::Allowance::NotShrunk);
    assert_eq!(
        store::allow_shrink(&pool, Catalogue::Openalex)
            .await
            .unwrap(),
        store::Allowance::NoState
    );
}

/// A full import that starts over in a generation of its own (`Job::new_generation`: a cut-off
/// attempt of another dump is dropped) counts only the cards of its own generation for the floor:
/// the attempt's cards are removed at its end like any it did not read. An allowance to shrink
/// given to the attempt does not carry over.
#[sqlx::test(migrations = "../../migrations")]
async fn a_full_import_that_starts_over_counts_its_own_cards_for_the_floor(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Fixture::new(Catalogue::Wikidata, cards(25));
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    // The next full import writes 20 of the 25, then breaks off.
    *fixture.fail_after.lock().unwrap() = Some(2);
    *fixture.next.lock().unwrap() = Some(Run::Import);
    run::step(&fixture, &ctx).await.unwrap_err();
    assert_eq!(state(&pool, Catalogue::Wikidata).await.generation_cards, 20);
    // An allowance given to that attempt (after a `shrunk` failure) is no allowance for another
    // dump's: starting over takes it back.
    sqlx::query("UPDATE catalogue_state SET shrink_allowed=true WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    // It starts over (another dump) and reads 10: under half of the 25, the floor holds.
    fixture.items.lock().unwrap().truncate(10);
    fixture.start_over.store(true, Ordering::SeqCst);
    let failed = run::step(&fixture, &ctx).await.unwrap_err();
    assert_eq!(pinakes_core::catalogue::failure::shown(&failed), "shrunk");
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 25);
    assert_eq!(state(&pool, Catalogue::Wikidata).await.generation_cards, 10);
}

/// A full import the operator forces (`catalogue import --force`: `run_once_with` expecting the
/// drop) removes what it did not read, however few it read. A state row from before scopes were
/// kept takes its scope from the limit its position records: a lower limit is narrower.
#[sqlx::test(migrations = "../../migrations")]
async fn a_forced_import_and_a_lower_limit_go_through_the_floor(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Arc::new(Fixture::new(Catalogue::Wikidata, cards(25)));
    assert_eq!(run::step(&*fixture, &ctx).await.unwrap(), Next::Again);
    fixture.items.lock().unwrap().truncate(3);
    let (state, _) = run::run_once_with(
        fixture.clone(),
        &ctx,
        Run::Import,
        true,
        async { Ok(()) },
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        (state.cards, count(&pool, Catalogue::Wikidata).await),
        (3, 3)
    );
    // No scope recorded, the position's limit none: a limit of 1 now is narrower.
    sqlx::query("UPDATE catalogue_state SET scope=NULL,position='{\"limit\": null}' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    let mut config = (*ctx.config).clone();
    config.catalogues.wikidata.limit = Some(1);
    let limited = Context {
        config: Arc::new(config),
        ..ctx.clone()
    };
    fixture.items.lock().unwrap().truncate(1);
    *fixture.next.lock().unwrap() = Some(Run::Import);
    assert_eq!(run::step(&*fixture, &limited).await.unwrap(), Next::Again);
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 1);
}

/// No scope recorded (a state row from before scopes were kept) counts as the same scope: the
/// floor holds. The count it compares is the import's own (`generation_cards`).
#[sqlx::test(migrations = "../../migrations")]
async fn a_catalogue_without_a_recorded_scope_keeps_the_floor(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let sites: Vec<Card> = cards(8)
        .into_iter()
        .map(|mut c| {
            c.source_id = c.source_id.replace('Q', "site-");
            c
        })
        .collect();
    let fixture = Fixture::new(Catalogue::Tranco, sites);
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    assert_eq!(state(&pool, Catalogue::Tranco).await.generation_cards, 8);
    sqlx::query("UPDATE catalogue_state SET scope=NULL WHERE catalogue='tranco'")
        .execute(&pool)
        .await
        .unwrap();
    fixture.items.lock().unwrap().truncate(3);
    *fixture.next.lock().unwrap() = Some(Run::Import);
    assert_eq!(
        pinakes_core::catalogue::failure::shown(&run::step(&fixture, &ctx).await.unwrap_err()),
        "shrunk"
    );
    let s = state(&pool, Catalogue::Tranco).await;
    assert_eq!((s.cards, s.generation_cards, s.generation), (8, 3, 2));
}

/// The search revision (search pages' ETags) moves with cards inserted, removed or changed, never
/// with a re-import that only stamps unchanged cards; every write is counted by outcome
/// (`pinakes_catalogue_cards_total`).
#[sqlx::test(migrations = "../../migrations")]
async fn only_changed_cards_move_the_search_revision_and_every_write_is_counted(pool: PgPool) {
    let revision = || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT revision FROM search_revision")
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let counted = |outcome| pinakes_core::telemetry::catalogue_cards_counted("tranco", outcome);
    let before = (
        counted("inserted"),
        counted("unchanged"),
        counted("rejected"),
    );
    let mut invalid = card(99);
    invalid.uri = "javascript:alert(1)".into();
    let mut cards: Vec<Card> = cards(5);
    for c in &mut cards {
        c.source_id = c.source_id.replace('Q', "site-");
    }
    let first = revision().await;
    store::upsert(
        &pool,
        Catalogue::Tranco,
        1,
        &[cards.clone(), vec![invalid]].concat(),
        None,
    )
    .await
    .unwrap();
    let inserted = revision().await;
    assert!(inserted > first);
    // A re-import of the same cards: stamps only.
    store::upsert(&pool, Catalogue::Tranco, 2, &cards, None)
        .await
        .unwrap();
    assert_eq!(revision().await, inserted);
    // Other tests of this binary write Tranco cards too: at least these.
    assert!(counted("inserted") >= before.0 + 5);
    assert!(counted("unchanged") >= before.1 + 5);
    assert!(counted("rejected") > before.2);
    // A write that changes nothing moves nothing either; a changed card does.
    store::upsert(&pool, Catalogue::Tranco, 2, &cards[..1], None)
        .await
        .unwrap();
    assert_eq!(revision().await, inserted);
    cards[0].name = "Renamed".into();
    store::upsert(&pool, Catalogue::Tranco, 2, &cards[..1], None)
        .await
        .unwrap();
    let changed = revision().await;
    assert!(changed > inserted);
    // Removing nothing moves nothing; a removal does.
    store::remove(&pool, Catalogue::Tranco, &["nothing".into()], None)
        .await
        .unwrap();
    assert_eq!(revision().await, changed);
    store::remove(&pool, Catalogue::Tranco, &["site-1".into()], None)
        .await
        .unwrap();
    assert!(revision().await > changed);
}

/// What a run can't apply is refused once through `Job::refuse`: the failure is recorded once,
/// the run and its cursor go (the large-import turn is free: another large catalogue's import
/// starts), and the position names the version with its source and limit. The task's next tries
/// find it refused (`Job::refused_before`) and end at once, recording nothing, until the refusal
/// is cleared (`store::clear_refusal`): then it is read again.
#[sqlx::test(migrations = "../../migrations")]
async fn a_refusal_is_recorded_once_frees_the_turn_and_is_not_read_again(pool: PgPool) {
    let _tasks = TASKS.lock().await;
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Arc::new(Fixture::new(Catalogue::Wikidata, cards(5)));
    fixture.refuse.store(true, Ordering::SeqCst);
    fixture.always_import.store(true, Ordering::SeqCst);
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    until("three tries after the refusal", || async {
        fixture.imports.load(Ordering::SeqCst) >= 4
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    // One more try, whole (the stop may have cut one off): it ends at once, cleared.
    let again = run::step(&*fixture, &ctx).await.unwrap_err();
    assert!(again.is::<run::StillRefused>(), "{again}");
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(s.error_count, 1, "recorded once");
    assert_eq!(
        s.last_error.as_deref(),
        Some("refused (v1 can't be applied)")
    );
    assert_eq!((s.run.as_deref(), s.cursor.as_ref()), (None, None));
    assert!(s.last_import_at.is_none());
    let position = s.position.clone().unwrap();
    assert_eq!(
        (
            &position["refused"],
            &position["refused_source"],
            &position["refused_limit"]
        ),
        (&json!("v1"), &json!(null), &json!(null))
    );
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 0);
    // The turn is free: another large catalogue's first import runs to its end.
    let other = Fixture::new(Catalogue::Musicbrainz, vec![]);
    *other.items.lock().unwrap() = cards(2)
        .into_iter()
        .map(|c| Card {
            uri: format!("https://musicbrainz.org/artist/{}", c.source_id),
            r#type: "MusicGroup".into(),
            ..c
        })
        .collect();
    let waits = |s: &State| s.waiting.clone().unwrap_or_default();
    let mut ran = false;
    for _ in 0..50 {
        match run::step(&other, &ctx).await.unwrap() {
            Next::Again => {
                ran = true;
                break;
            }
            Next::Wait(_) => {
                let s = state(&pool, Catalogue::Musicbrainz).await;
                assert!(!waits(&s).contains("wikidata"), "{}", waits(&s));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    assert!(ran, "the other large import ran");
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(run::run(fixture.clone(), ctx.clone(), shutdown));
    // Cleared, the version is read again: the import finishes.
    assert_eq!(
        store::clear_refusal(&pool, Catalogue::Wikidata)
            .await
            .unwrap(),
        Some(json!("v1"))
    );
    until("the import after the refusal is cleared", || async {
        state(&pool, Catalogue::Wikidata)
            .await
            .last_import_at
            .is_some()
    })
    .await;
    stop.send(true).unwrap();
    task.await.unwrap();
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!((s.error_count, s.cards), (1, 5));
    assert!(s.position.unwrap_or_default().get("refused").is_none());
    assert_eq!(
        store::clear_refusal(&pool, Catalogue::Wikidata)
            .await
            .unwrap(),
        None
    );
}

/// A full import that reads no record at all is refused as `empty`, a first one too: nothing is
/// removed, the import is not marked done, the version it named is remembered (and not read
/// again), and the version shown stays the last applied one.
#[sqlx::test(migrations = "../../migrations")]
async fn a_full_import_that_reads_no_record_is_refused(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    // A first import.
    let first = Fixture::new(Catalogue::Openalex, vec![]);
    let failed = run::step(&first, &ctx).await.unwrap_err();
    assert_eq!(
        pinakes_core::catalogue::failure::shown(&failed),
        // The version a digest: it might be an upstream's text.
        format!(
            "empty (no record read in {})",
            run::shown_version(&json!("v1"))
        )
    );
    let s = state(&pool, Catalogue::Openalex).await;
    assert_eq!((s.last_import_at, s.run.as_deref()), (None, None));
    assert_eq!(s.position.unwrap()["refused"], json!("v1"));
    // Asked again, the refused version ends the run at once.
    *first.next.lock().unwrap() = Some(Run::Import);
    let again = run::step(&first, &ctx).await.unwrap_err();
    assert!(again.is::<run::StillRefused>(), "{again}");
    // A re-import over stored cards.
    let held = Fixture::new(Catalogue::Wikidata, cards(5));
    assert_eq!(run::step(&held, &ctx).await.unwrap(), Next::Again);
    sqlx::query("UPDATE catalogue_state SET upstream_version='applied' WHERE catalogue='wikidata'")
        .execute(&pool)
        .await
        .unwrap();
    let before = state(&pool, Catalogue::Wikidata).await;
    held.items.lock().unwrap().clear();
    *held.next.lock().unwrap() = Some(Run::Import);
    let failed = run::step(&held, &ctx).await.unwrap_err();
    assert!(
        pinakes_core::catalogue::failure::shown(&failed).starts_with("empty"),
        "{failed}"
    );
    let s = state(&pool, Catalogue::Wikidata).await;
    assert_eq!(count(&pool, Catalogue::Wikidata).await, 5);
    assert_eq!(
        (s.cards, s.last_import_at, s.upstream_version.as_deref()),
        (5, before.last_import_at, Some("applied"))
    );
    assert_eq!(s.position.unwrap()["refused"], json!("v1"));
}

/// A full import abandoned answers its request only when it was the import asked for: one asked
/// for (`--request`) while an unasked import ran, which is then refused, stands.
#[sqlx::test(migrations = "../../migrations")]
async fn a_request_made_while_a_refused_import_ran_stands(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Fixture::new(Catalogue::Openalex, cards(5));
    fixture.refuse.store(true, Ordering::SeqCst);
    fixture.request_during.store(true, Ordering::SeqCst);
    let failed = run::step(&fixture, &ctx).await.unwrap_err();
    assert!(failed.is::<run::Abandoned>(), "{failed}");
    let s = state(&pool, Catalogue::Openalex).await;
    assert_eq!(
        s.import_requested.as_deref(),
        Some("asked for while it ran")
    );
    // The import asked for reads the refused version again (a full import asked for does), and
    // its end answers the request.
    assert_eq!(run::step(&fixture, &ctx).await.unwrap(), Next::Again);
    let s = state(&pool, Catalogue::Openalex).await;
    assert_eq!((s.import_requested, s.cards), (None, 5));
}

/// A try that finds its version refused before leaves the state row as it found it: no new
/// generation, the same count, and the phase `failed` the refusal left (`catalogue status`).
#[sqlx::test(migrations = "../../migrations")]
async fn a_try_that_finds_a_refusal_changes_nothing_in_the_state(pool: PgPool) {
    let (ctx, _dir) = context(&pool, plenty());
    let fixture = Fixture::new(Catalogue::Openalex, cards(5));
    fixture.refuse.store(true, Ordering::SeqCst);
    fixture.always_import.store(true, Ordering::SeqCst);
    let failed = run::step(&fixture, &ctx).await.unwrap_err();
    // As the task records it.
    run::record_failure(
        &pool,
        Catalogue::Openalex,
        &pinakes_core::catalogue::failure::shown(&failed),
    )
    .await
    .unwrap();
    let refused = state(&pool, Catalogue::Openalex).await;
    assert_eq!(refused.phase, "failed");
    for _ in 0..2 {
        let again = run::step(&fixture, &ctx).await.unwrap_err();
        assert!(again.is::<run::StillRefused>(), "{again}");
        let s = state(&pool, Catalogue::Openalex).await;
        assert_eq!(
            (s.generation, s.generation_cards, s.phase.as_str(), s.run),
            (refused.generation, refused.generation_cards, "failed", None)
        );
    }
}
