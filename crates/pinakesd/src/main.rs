use anyhow::{bail, Context, Result};
use futures_util::FutureExt;
use pinakes_core::{
    api::{self, AppState},
    catalogue::Catalogue,
    config::Config,
    ingest, migrate, queue,
};
use std::{path::PathBuf, time::Duration};
use tokio::sync::watch;

fn main() -> Result<()> {
    let (config, command) = parse_args(std::env::args().skip(1))?;
    // The parse worker runs before any runtime starts: its memory limit is for one thread's
    // parse, not for a runtime's threads and their address space.
    if let Command::ParseWorker(secs) = command {
        std::process::exit(pinakes_core::resolver::html::worker_main(secs));
    }
    // Every TLS connection's rustls provider (with two linked, rustls picks none).
    pinakes_core::resolver::egress::install_crypto_provider();
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(serve(config, command));
    // Whatever still runs on a blocking thread (a dump write, a parse) is left: the process
    // ends here, within the shutdown grace.
    runtime.shutdown_background();
    result
}
/// The connections of the daemon's own pool: the workers, ingestion and the background passes.
/// The API has a pool of its own (`api::pool_options`).
const POOL_CONNECTIONS: u32 = 20;
/// How long a stopping daemon waits for its pool's connections to close.
const POOL_CLOSE: Duration = Duration::from_secs(5);
/// How often retention and orphan cleanup run.
const MAINTENANCE_PERIOD: Duration = Duration::from_secs(3600);
/// The catalogue join checks one pass takes (`catalogue::join::drain`).
const JOIN_BATCH: i64 = 100;
/// The catalogue cards whose extras one pass reads (`catalogue::extras::run_due`).
const EXTRAS_BATCH: i64 = 20;

async fn serve(config: Option<PathBuf>, command: Command) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "pinakes=info,pinakes_core=info,sqlx=warn".into());
    tracing_subscriber::util::SubscriberInitExt::try_init(subscriber(filter, std::io::stdout))?;
    let (migrate_only, reextract, catalogue) = match command {
        Command::Serve => (false, None, None),
        Command::Migrate => (true, None, None),
        Command::Reextract(routes) => (false, Some(routes), None),
        Command::Catalogue(command) => (false, None, Some(command)),
        Command::Reindex => return reindex(config).await,
        Command::Print(text) => {
            println!("{text}");
            return Ok(());
        }
        Command::Healthcheck => return healthcheck(config.as_deref()).await,
        Command::ParseWorker(_) => unreachable!("handled before the runtime"),
    };
    // The signal handlers come first, so a stop is heeded during startup, a migration and a
    // re-extraction too (as a container's first process the daemon has no default handlers).
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate()).context("SIGTERM handler")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("SIGINT handler")?;
    let stop = async move {
        tokio::select! { _=terminate.recv()=>{}, _=interrupt.recv()=>{} }
    };
    tokio::pin!(stop);
    let one_shot = migrate_only || reextract.is_some() || catalogue.is_some();
    let daemon = tokio::select! {
        // Each step so far is a transaction of its own: one cut off is rolled back.
        _ = &mut stop => {
            anyhow::ensure!(!one_shot, "stopped by a signal before it finished");
            tracing::info!("stopped by a signal during startup");
            return Ok(());
        }
        daemon = start(config, migrate_only, reextract, catalogue) => daemon?,
    };
    match daemon {
        Some(daemon) => daemon.run(stop).await,
        None => Ok(()),
    }
}

/// The running daemon: its background tasks and workers, and what stops them.
struct Daemon {
    tasks: Tasks,
    workers: tokio::task::JoinSet<()>,
    shutdown: watch::Sender<bool>,
    grace: Duration,
    pool: sqlx::PgPool,
    instance_lock: std::sync::Arc<tokio::sync::Mutex<pinakes_core::locks::InstanceLock>>,
    /// Ends once the instance lock is lost, never otherwise.
    lock_lost: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
}
impl Daemon {
    async fn run(self, stop: impl std::future::Future<Output = ()>) -> Result<()> {
        let result = supervise(
            stop,
            self.lock_lost,
            self.tasks,
            self.workers,
            self.shutdown,
            self.grace,
        )
        .await;
        // The lock goes last, after every task that writes.
        drop(self.instance_lock);
        // Closing waits for every connection to come back: no longer than a few seconds, since
        // a database that does not answer may be why the daemon stops.
        let _ = tokio::time::timeout(POOL_CLOSE, self.pool.close()).await;
        result
    }
}

/// What a daemon that has lost its instance lock names as the task that ended.
const INSTANCE_LOCK: &str = "instance lock";
/// The daemon's background tasks, by name.
#[derive(Default)]
struct Tasks(tokio::task::JoinSet<Ended>);
/// How a background task ended.
struct Ended {
    name: &'static str,
    panicked: bool,
    /// Whether the task runs until shutdown: ending earlier is a failure.
    lasting: bool,
}
impl Tasks {
    /// A task that runs until shutdown. When it ends before, or panics, the daemon stops.
    fn spawn(
        &mut self,
        name: &'static str,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.add(name, true, task);
    }
    /// A task that ends by itself when its feature is off. When it panics, the daemon stops.
    fn spawn_optional(
        &mut self,
        name: &'static str,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.add(name, false, task);
    }
    fn add(
        &mut self,
        name: &'static str,
        lasting: bool,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.0.spawn(async move {
            let panicked = std::panic::AssertUnwindSafe(task)
                .catch_unwind()
                .await
                .is_err();
            Ended {
                name,
                panicked,
                lasting,
            }
        });
    }
}

/// Run until `stop` (a signal), until `lock_lost` (the instance lock is gone), or until a
/// background task or a worker ends by itself or panics: a daemon that kept answering with a
/// dead ingestion, grouping or cleanup loop would look healthy and fall behind. Then signal
/// shutdown and give everything `grace` to finish; what still runs after it is dropped. From
/// the instant the lock is lost, before the shutdown or during it, what runs has
/// `locks::LOST_GRACE` at most: nothing is finished without the lock. An error names what ended
/// early, so the process exits non-zero and its supervisor starts it again.
async fn supervise(
    stop: impl std::future::Future<Output = ()>,
    lock_lost: impl std::future::Future<Output = ()>,
    mut tasks: Tasks,
    mut workers: tokio::task::JoinSet<()>,
    shutdown: watch::Sender<bool>,
    grace: Duration,
) -> Result<()> {
    tokio::pin!(stop, lock_lost);
    let mut lost = false;
    let failed: Option<&'static str> = loop {
        tokio::select! {
            _ = &mut stop => break None,
            _ = &mut lock_lost => {
                lost = true;
                break Some(INSTANCE_LOCK);
            }
            Some(ended) = tasks.0.join_next() => match ended {
                Ok(Ended { panicked: false, lasting: false, .. }) => {}
                Ok(ended) => break Some(ended.name),
                Err(_) => break Some("background task"),
            },
            Some(_) = workers.join_next() => break Some("queue worker"),
        }
    };
    if let Some(name) = failed {
        tracing::error!(task = name, "a background task ended; stopping the daemon");
    }
    let lost_grace = pinakes_core::locks::LOST_GRACE;
    let stopping = tokio::time::Instant::now();
    let mut ends = stopping + if lost { grace.min(lost_grace) } else { grace };
    let _ = shutdown.send(true);
    // A task or worker that panics while it stops is a failure too.
    let mut panicked: Option<&'static str> = None;
    let drain = async {
        while let Some(ended) = tasks.0.join_next().await {
            match ended {
                Ok(Ended {
                    panicked: false, ..
                }) => {}
                Ok(ended) => panicked = panicked.or(Some(ended.name)),
                Err(_) => panicked = panicked.or(Some("background task")),
            }
        }
        while let Some(ended) = workers.join_next().await {
            if ended.is_err() {
                panicked = panicked.or(Some("queue worker"));
            }
        }
    };
    let finished = {
        tokio::pin!(drain);
        loop {
            tokio::select! {
                finished = tokio::time::timeout_at(ends, &mut drain) => break finished.is_ok(),
                // The lock is watched while the daemon stops too.
                _ = &mut lock_lost, if !lost => {
                    lost = true;
                    ends = ends.min(tokio::time::Instant::now() + lost_grace);
                }
            }
        }
    };
    if !finished {
        // The grace this stop had: after a lost lock, no longer than `LOST_GRACE` from then.
        tracing::warn!(
            grace_secs = ends.duration_since(stopping).as_secs_f64(),
            lock_lost = lost,
            "shutdown grace passed; stopping with work still running"
        );
    }
    match (failed, panicked) {
        (Some(name), _) => bail!("{name} ended before shutdown"),
        (None, Some(name)) => bail!("{name} panicked while stopping"),
        (None, None) => Ok(()),
    }
}

/// Everything up to the listeners: `None` for a command that has finished (`--migrate`,
/// `reextract`, `catalogue`).
async fn start(
    config: Option<PathBuf>,
    migrate_only: bool,
    reextract: Option<Vec<String>>,
    catalogue: Option<CatalogueCommand>,
) -> Result<Option<Daemon>> {
    // Every HTML parse runs in a child `pinakesd parse-worker`, killed at its limits; a daemon
    // that cannot run one does not serve.
    pinakes_core::resolver::html::set_worker(std::env::current_exe()?, ["parse-worker"]);
    pinakes_core::resolver::html::check_worker()
        .context("the parse worker (`pinakesd parse-worker`) does not run")?;
    let config = Config::load(config.as_deref())?;
    for key in &config.ignored {
        tracing::warn!(key, "config key ignored: this build no longer reads it");
    }
    pinakes_core::configure_sources(&config);
    // A drop refuses before it touches the database.
    if let Some(CatalogueCommand::Drop(name)) = &catalogue {
        refuse_enabled_drop(&config, *name)?;
    }
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(POOL_CONNECTIONS)
        .connect(&config.database_url)
        .await?;
    migrate(&pool).await?;
    if migrate_only {
        return Ok(None);
    }
    if let Some(command) = catalogue {
        catalogue_command(&pool, &config, command, &mut std::io::stdout()).await?;
        return Ok(None);
    }
    // Build the public document now, so a malformed recipe file stops startup before workers,
    // ingestion and the listeners start.
    let _ = api::openapi_document();
    let instance_lock = pinakes_core::locks::own_database(&pool).await?;
    if let Some(routes) = reextract {
        let scrubbed = pinakes_core::changes::scrub_stored(&pool).await?;
        println!("scrubbed {scrubbed} posts gone or opted out");
        let requeued = queue::reextract(&pool, &routes).await?;
        println!("re-queued {requeued} resources");
        return Ok(None);
    }
    ingest::check_feed(&pool, &config.nexus_url).await?;
    pinakes_core::groups::configure(&pool, &config.groups).await?;
    pinakes_core::also_on::configure(&pool, &config).await?;
    pinakes_core::catalogue::store::sync_switches(&pool, &config.catalogues).await?;
    let api_pool = api::pool_options().connect(&config.database_url).await?;
    let mut state = AppState::new(api_pool, config.clone())?;
    let search_index = pinakes_core::search_index::SearchIndex::on_disk(&config.search.index_dir);
    search_index.set_catalogues(&config.catalogues.enabled_names());
    search_index.set_bounds(
        config.search.index_searches,
        Duration::from_millis(config.search.index_budget_ms),
    );
    state.search_index = search_index.clone();
    // Both listeners are bound before any task or worker starts: from here on nothing waits,
    // so a signal during startup never cuts off a worker that has claimed a job.
    let admin = tokio::net::TcpListener::bind(&config.admin_listen).await?;
    let admin_address = admin.local_addr()?;
    let listener = tokio::net::TcpListener::bind(&config.listen).await?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // The shutdown starts when a task or worker ends, the lock is lost or a signal comes: from
    // then on the admin `/healthz` answers 503.
    let stopping = state.stopping.clone();
    let mut stop_seen = shutdown_rx.clone();
    tokio::spawn(async move {
        let _ = stop_seen.changed().await;
        stopping.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let mut tasks = Tasks::default();
    let instance_lock = std::sync::Arc::new(tokio::sync::Mutex::new(instance_lock));
    // The lock is watched until the daemon has stopped, through its shutdown too.
    let watched = pinakes_core::locks::InstanceLock::watch(instance_lock.clone());
    let lock_lost = Box::pin(async move {
        watched.await;
        tracing::error!(
            "the instance lock's database session is gone or does not answer; stopping"
        );
    });
    // One Egress for the resolvers and the also-on sources: the per-host budgets are shared.
    let egress = pinakes_core::resolver::egress::Egress::new(config.egress.clone());
    let images = pinakes_core::catalogue::enrichment::Reader::new(egress.clone(), &config);
    state.images = Some(images.clone());
    // The images and links of the cards searches show, and of the best known ones of each type.
    tasks.spawn(
        "catalogue images",
        pinakes_core::catalogue::enrichment::fill::run(pool.clone(), images, shutdown_rx.clone()),
    );
    // The Tranco catalogue reads homepages through the same egress.
    let importer_egress = egress.clone();
    // The Wikidata importer's API requests take the egress's turn for www.wikidata.org.
    pinakes_core::catalogue::wikidata::net::share_egress_pace(egress.clone());
    let workers = queue::spawn_with_egress(
        pool.clone(),
        config.clone(),
        state.wake.clone(),
        shutdown_rx.clone(),
        state.metrics.clone(),
        egress.clone(),
    )?;
    let extras_egress = egress.clone();
    tasks.spawn_optional(
        "also-on",
        pinakes_core::also_on::run(
            pool.clone(),
            pinakes_core::also_on::Context {
                egress,
                config: std::sync::Arc::new(config.clone()),
            },
            pinakes_core::also_on::registry(),
            shutdown_rx.clone(),
        ),
    );
    let ingest_state = state.clone();
    let ingest_pool = pool.clone();
    let mut ingest_shutdown = shutdown_rx.clone();
    tasks.spawn("ingestion", async move {
        // An answer that starts the feed over is confirmed by the next read, `poll_secs` later.
        let mut resets =
            ingest::Resets::new(Duration::from_secs(ingest_state.config.poll_secs));
        loop {
            // A panicking line is skipped inside `apply`; anything else that panics is counted
            // (`pinakes_ingest_panics_total`) and retried like an error with the cursor held.
            let poll = std::panic::AssertUnwindSafe(ingest::poll_referenced(
                &ingest_pool,
                &ingest_state.config.nexus_url,
                &ingest_state.nexus,
                &ingest_state.config.ingest,
                &ingest_state.metrics,
                &mut resets,
            ))
            .catch_unwind();
            let polled = tokio::select! { _=ingest_shutdown.changed()=>break,result=poll=>result.unwrap_or_else(|_| { ingest_state.metrics.ingest_panics.inc(); Err(anyhow::anyhow!("ingestion panicked")) }) };
            match polled {
                Ok((poll, referenced)) => {
                    if poll.lines > 0 {
                        tracing::info!(lines = poll.lines, "ingested Nexus batch");
                        // A link a catalogue card holds gets its card now, before a worker
                        // would fetch it.
                        pinakes_core::catalogue::join::referenced(
                            &ingest_pool,
                            &ingest_state.config.queue,
                            &referenced,
                        )
                        .await;
                        ingest_state.wake.notify_waiters();
                    }
                    // More may wait: the next page at once. After a reset, while a reset
                    // waits for its confirming read, and when the feed held nothing new, the
                    // next poll waits.
                    if poll.again {
                        continue;
                    }
                }
                Err(e) => {
                    tracing::warn!(error=%pinakes_core::resolver::log_error(&e),"ingestion will retry")
                }
            }
            tokio::select! { _=ingest_shutdown.changed()=>break,_=tokio::time::sleep(Duration::from_secs(ingest_state.config.poll_secs))=>{} }
        }
    });
    // Links built from a card of a catalogue that is off now go back to the fetch queue: the
    // joins task does that first, in the background (until then an answer shows nothing of such a
    // catalogue), then checks the links each card's write names. With every catalogue off it
    // checks the queue every ten minutes (it finds nothing there).
    let join_pool = pool.clone();
    let join_config = config.queue.clone();
    let mut join_shutdown = shutdown_rx.clone();
    tasks.spawn("catalogue joins", async move {
        let mut swept = false;
        loop {
            if !swept {
                let sweep = pinakes_core::catalogue::join::sweep(&join_pool, &join_config.catalogues, join_config.osm_catalogue);
                let swept_now = tokio::select! { _=join_shutdown.changed()=>break,result=sweep=>result };
                pinakes_core::telemetry::background_pass("catalogue_sweep", &swept_now);
                match swept_now {
                    Ok(released) => {
                        if released > 0 {
                            tracing::info!(resources = released, "links built from a catalogue that is off are fetched again");
                        }
                        swept = true;
                    }
                    Err(error) => {
                        tracing::warn!(kind = pinakes_core::resolver::error_class(&error),"the catalogue sweep failed; it is tried again in a minute");
                        tokio::select! {_=join_shutdown.changed()=>break,_=tokio::time::sleep(Duration::from_secs(60))=>{}}
                        continue;
                    }
                }
            }
            let batch = tokio::select! { _=join_shutdown.changed()=>break,result=pinakes_core::catalogue::join::drain(&join_pool,&join_config,JOIN_BATCH)=>result };
            pinakes_core::telemetry::background_pass("catalogue_joins", &batch);
            let drained = match batch {
                Ok(n) => n as i64,
                Err(error) => {
                    tracing::warn!(kind = pinakes_core::resolver::error_class(&error),"catalogue join checks will retry");
                    0
                }
            };
            match join_pause(drained, join_config.catalogues.is_empty()) {
                None => tokio::task::yield_now().await,
                Some(pause) => {
                    tokio::select! {_=join_shutdown.changed()=>break,_=tokio::time::sleep(pause)=>{}}
                }
            }
        }
    });
    // The extras of cards built from catalogue cards (their Wikipedia summary), as they come due.
    // With no catalogue on, none: nothing is read for a catalogue that is off.
    let extras_pool = pool.clone();
    let extras_catalogues = config.queue.catalogues.clone();
    let mut extras_shutdown = shutdown_rx.clone();
    tasks.spawn("catalogue extras", async move {
        if extras_catalogues.is_empty() {
            let _ = extras_shutdown.changed().await;
            return;
        }
        loop {
            let batch = tokio::select! { _=extras_shutdown.changed()=>break,result=pinakes_core::catalogue::extras::run_due(&extras_pool,&extras_egress,&extras_catalogues,EXTRAS_BATCH)=>result };
            pinakes_core::telemetry::background_pass("catalogue_extras", &batch);
            match batch {
                Ok(n) if n as i64 == EXTRAS_BATCH => continue,
                Err(error) => {
                    tracing::warn!(kind = pinakes_core::resolver::error_class(&error),"catalogue extras will retry")
                }
                _ => {}
            }
            tokio::select! {_=extras_shutdown.changed()=>break,_=tokio::time::sleep(Duration::from_secs(2))=>{}}
        }
    });
    // The cards each catalogue that is on stores, by type, counted here so that no search does.
    tasks.spawn(
        "catalogue counts",
        pinakes_core::catalogue::counts::run(
            state.type_counts.clone(),
            pool.clone(),
            config
                .catalogues
                .enabled_names()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            shutdown_rx.clone(),
        ),
    );
    let group_pool = pool.clone();
    let group_config = config.groups.clone();
    let mut group_shutdown = shutdown_rx.clone();
    tasks.spawn("grouping", async move {
        loop {
            let batch = tokio::select! { _=group_shutdown.changed()=>break,result=pinakes_core::groups::drain(&group_pool,&group_config,25)=>result };
            pinakes_core::telemetry::background_pass("grouping", &batch);
            match batch {
                Ok(25) => {
                    tokio::task::yield_now().await;
                    continue;
                }
                Err(error) => {
                    tracing::warn!(error = %pinakes_core::resolver::log_error(&error),"group reconciliation will retry")
                }
                _ => {}
            }
            tokio::select! {_=group_shutdown.changed()=>break,_=tokio::time::sleep(Duration::from_secs(2))=>{}}
        }
    });
    tasks.spawn(
        "text index",
        search_index.run(
            pool.clone(),
            Duration::from_secs(config.search.index_commit_secs),
            state.metrics.search_index_pass.clone(),
            state.metrics.search_index_open.clone(),
            shutdown_rx.clone(),
        ),
    );
    tasks.spawn_optional(
        "same-event hints",
        pinakes_core::same_event::run(pool.clone(), config.clone(), shutdown_rx.clone()),
    );
    tasks.spawn_optional(
        "same-recording hints",
        pinakes_core::same_recording::run(pool.clone(), config.clone(), shutdown_rx.clone()),
    );
    tasks.spawn(
        "maintenance",
        pinakes_core::maintenance::run(
            pool.clone(),
            config.grace_days,
            config.preview_grace_hours,
            config.cleanup_cascade_rows,
            config.refresh.retention_days,
            config.also_on.prune_batch,
            MAINTENANCE_PERIOD,
            shutdown_rx.clone(),
        ),
    );
    tasks.spawn(
        "ODbL dump",
        pinakes_core::osm_dump::run(
            pool.clone(),
            PathBuf::from(&config.osm.dump_dir),
            Duration::from_secs(config.osm.dump_every_hours * 3600),
            config
                .catalogues
                .enabled(pinakes_core::catalogue::Catalogue::Osm),
            shutdown_rx.clone(),
        ),
    );
    // One task per catalogue that is on and has an importer; a catalogue that is off starts none.
    let catalogues = pinakes_core::catalogue::run::Context::new(
        pool.clone(),
        std::sync::Arc::new(config.clone()),
    );
    let importers = pinakes_core::catalogue::run::importers(&config, &importer_egress);
    for importer in pinakes_core::catalogue::run::to_start(importers, &config) {
        tasks.spawn(
            importer.catalogue().task_name(),
            pinakes_core::catalogue::run::run(importer, catalogues.clone(), shutdown_rx.clone()),
        );
    }
    if let Err(error) = pinakes_core::catalogue::run::note_unstarted(&pool, &config).await {
        tracing::warn!(error = %pinakes_core::resolver::log_error(&error), "why a catalogue has no importer is not recorded");
    }
    warn_admin_listener(admin_address);
    warn_admin_without_token(admin_address, config.admin_token.is_some());
    let admin_app = api::admin_router(state.clone());
    let mut admin_shutdown = shutdown_rx.clone();
    tasks.spawn("admin listener", async move {
        let served = axum::serve(admin, admin_app)
            .with_graceful_shutdown(async move {
                let _ = admin_shutdown.changed().await;
            })
            .await;
        if let Err(error) = served {
            tracing::error!(error = %pinakes_core::resolver::log_error(&error), "the admin listener failed");
        }
    });
    tracing::info!(listen=%config.listen,"Pinakes started");
    if config.pubky.enabled {
        pinakes_core::resolver::pubky_apps::log_links_off();
    }
    let public_app =
        api::router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
    let mut public_shutdown = shutdown_rx.clone();
    tasks.spawn("public listener", async move {
        let served = axum::serve(listener, public_app)
            .with_graceful_shutdown(async move {
                let _ = public_shutdown.changed().await;
            })
            .await;
        if let Err(error) = served {
            tracing::error!(error = %pinakes_core::resolver::log_error(&error), "the public listener failed");
        }
    });
    // Once the listeners serve: what switched-off also-on sources wrote leaves the cards no
    // refresh reads (`also_on::unhint`), a step that never stops the daemon.
    let unhint_pool = pool.clone();
    let mut unhint_shutdown = shutdown_rx.clone();
    tasks.spawn_optional("also-on cards no refresh reads", async move {
        tokio::select! { _=unhint_shutdown.changed()=>{}, _=pinakes_core::also_on::unhint_after_start(unhint_pool)=>{} }
    });
    Ok(Some(Daemon {
        tasks,
        workers,
        shutdown: shutdown_tx,
        grace: Duration::from_secs(config.shutdown_grace_secs),
        pool,
        instance_lock,
        lock_lost,
    }))
}

/// `pinakesd catalogue drop NAME` refuses a catalogue that is on in its configuration: a daemon
/// started with it would import it again.
fn refuse_enabled_drop(config: &Config, catalogue: Catalogue) -> Result<()> {
    if config.catalogues.enabled(catalogue) {
        bail!(
            "catalogue {catalogue} is enabled in this configuration, so its importer would fill it again: set [catalogues.{catalogue}] enabled = false (or [catalogues] enabled = false), restart pinakesd with it, then drop"
        );
    }
    Ok(())
}
/// `catalogue status` prints each catalogue's state; `catalogue drop NAME` deletes a catalogue's
/// cards and state while holding its lock, so no importer writes meanwhile. Both print to `out`.
async fn catalogue_command(
    pool: &sqlx::PgPool,
    config: &Config,
    command: CatalogueCommand,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    use pinakes_core::catalogue::{run::SessionLock, store};
    match command {
        CatalogueCommand::Status => {
            let states = store::states(pool).await?;
            writeln!(out, "{}", store::status_table(&config.catalogues, &states))?;
        }
        CatalogueCommand::AllowShrink(catalogue) => {
            match store::allow_shrink(pool, catalogue).await? {
                store::Allowance::Allowed => {}
                store::Allowance::NotShrunk => bail!("catalogue {catalogue} has no full import under way that failed as shrunk: there is nothing to allow"),
                store::Allowance::NoState => bail!("catalogue {catalogue} has no state yet: it has never run"),
            }
            writeln!(
                out,
                "the next full import of catalogue {catalogue} removes the cards it does not read, whatever their share; a run that failed as shrunk goes through at its next try"
            )?;
        }
        CatalogueCommand::ClearRefusal(catalogue) => {
            let Some(refused) = store::clear_refusal(pool, catalogue).await? else {
                bail!("catalogue {catalogue} has refused nothing: there is no refusal to clear");
            };
            let refused = match refused {
                serde_json::Value::String(version) => version,
                other => other.to_string(),
            };
            writeln!(
                out,
                "catalogue {catalogue}: the refusal of {refused} is cleared; its importer reads it again at its next run (refused again if it still can't be applied)"
            )?;
        }
        CatalogueCommand::Drop(catalogue) => {
            let Some(mut lock) = SessionLock::try_take(pool, catalogue.lock_key()).await? else {
                bail!("an importer of catalogue {catalogue} is running (a pinakesd started with it enabled): switch it off and restart that daemon, then drop");
            };
            // The lock is held until the cards, the state row and the files are gone, and watched
            // meanwhile: lost (its session ended), the drop stops, since an importer may hold
            // the lock by then. It is checked once more before the directory goes.
            let dropped = match lock
                .hold_while(
                    pinakes_core::locks::LOCK_CHECK,
                    drop_held(pool, catalogue, out),
                )
                .await
            {
                Ok(()) => remove_work_dir(&mut lock, config, catalogue, out).await,
                Err(error) => Err(error),
            };
            lock.release().await;
            dropped.map_err(|error| {
                if error.is::<pinakes_core::catalogue::run::CatalogueLockLost>() {
                    anyhow::anyhow!("the lock of catalogue {catalogue} was lost (its database session ended) while it was dropped: the drop stopped; run catalogue drop {catalogue} again")
                } else {
                    error
                }
            })?;
        }
        CatalogueCommand::Import {
            catalogue,
            request: true,
            ..
        } => {
            pinakes_core::catalogue::run::request_import(
                pool,
                catalogue,
                pinakes_core::catalogue::run::REQUESTED,
            )
            .await?;
            writeln!(out, "a full import of catalogue {catalogue} is asked for: the process running its importer starts it after an update under way, or at its next step (a full import under way is the one asked for)")?;
            // Whether one runs: its lock is held.
            if let Some(lock) = SessionLock::try_take(pool, catalogue.lock_key()).await? {
                lock.release().await;
                writeln!(out, "no process runs the importer of catalogue {catalogue} now: the next pinakesd started with it on (and http.contact set) starts the import, or run catalogue import {catalogue} with it stopped")?;
            }
        }
        CatalogueCommand::Import {
            catalogue,
            from,
            limit,
            reads,
            update,
            force,
            since,
            ..
        } => {
            let options = ImportOptions {
                catalogue,
                from: &from,
                limit,
                reads,
                update,
                force,
                since,
            };
            import(pool, config, options, out).await?;
        }
    }
    Ok(())
}

/// What `catalogue import` was given.
struct ImportOptions<'a> {
    catalogue: Catalogue,
    /// `--from`: once (software: once per registry, `REGISTRY=FILE|URL`).
    from: &'a [String],
    /// MusicBrainz and Wikidata: the card limit in place of the configured one (`--limit`).
    limit: Option<u64>,
    /// Tranco: at most this many homepages read (`--reads`).
    reads: Option<u64>,
    update: bool,
    /// A `--limit` below the cards stored (`--force`).
    force: bool,
    /// Wikidata: where the update reads the changes from (`--since`, with `--update`).
    since: Option<chrono::DateTime<chrono::Utc>>,
}
/// `catalogue import NAME`: one run of the catalogue's importer now, through the daemon's code
/// (`catalogue::run::run_once_with`): a full import, or with `--update` an update, from the
/// official files or `--from` ([`importer_for`]), with `--limit` in place of the configured limit
/// (below the cards stored only with `--force`). It prints why it waits, then the run that ran (an
/// update can hand over to a full import), the cards before and after, what the run wrote and the
/// catalogues' state.
async fn import(
    pool: &sqlx::PgPool,
    config: &Config,
    options: ImportOptions<'_>,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    use pinakes_core::catalogue::{run, store};
    let catalogue = options.catalogue;
    let mut config = config.clone();
    if let Some(limit) = options.limit {
        match catalogue {
            Catalogue::Musicbrainz => config.catalogues.musicbrainz.limit = Some(limit),
            Catalogue::Wikidata => config.catalogues.wikidata.limit = Some(limit),
            _ => {}
        }
    }
    let importer = importer_for(&config, &options)?;
    let before = store::state(pool, catalogue).await?;
    let cards = before.as_ref().map_or(0, |s| s.cards);
    let stored_limit = before
        .as_ref()
        .and_then(|s| s.position.as_ref())
        .and_then(|p| p.get("limit"))
        .and_then(|l| l.as_u64());
    let force = options.force;
    if let Some(limit) = config.catalogues.limit(catalogue) {
        // A limit other than the one the cards were read with makes a full import of the new
        // subset (an update hands over to one: Wikidata's past the five-day gap, or one already
        // asked for), which removes the others.
        if stored_limit != Some(limit) && i64::try_from(limit).is_ok_and(|l| l < cards) && !force {
            bail!("catalogue {catalogue} holds {cards} cards: a full import with --limit {limit} removes all but at most {limit} of them; add --force to do so");
        }
    }
    if !config.catalogues.enabled(catalogue) {
        writeln!(
            out,
            "catalogue {catalogue} is off in this configuration: its cards stay out of search and lookups until it is on"
        )?;
    }
    let ctx = run::Context::new(pool.clone(), std::sync::Arc::new(config.clone()));
    let started = std::time::Instant::now();
    let kind = if options.update {
        run::Run::Update
    } else {
        run::Run::Import
    };
    // `--force` says the drop is expected only for a `--limit` below the cards held and below the
    // one the cards were read with (none stored: every card): the shrink floor then lets the run
    // remove the rest. A full import with `--force` keeps the floor (`catalogue allow-shrink` lets
    // a real shrink through).
    let expect_shrink = force
        && options.limit.is_some_and(|l| {
            i64::try_from(l).is_ok_and(|l| l < cards) && stored_limit.is_none_or(|s| l < s)
        });
    // `--since` moves the position under the run's own lock, after the command's own refusals
    // (a refused command changes nothing), so no daemon can start an update in between.
    let since = options.since;
    let first = async {
        match since {
            Some(since) => move_position(pool, catalogue, since).await,
            None => Ok(()),
        }
    };
    let (state, written) = run::run_once_with(importer, &ctx, kind, expect_shrink, first, |why| {
        let _ = writeln!(out, "waiting: {why}");
    })
    .await?;
    // An update can have handed over to a full import (a limit changed, one asked for).
    let ran = if state.last_import_at != before.as_ref().and_then(|s| s.last_import_at) {
        run::Run::Import
    } else {
        kind
    };
    writeln!(
        out,
        "catalogue {catalogue}: {} finished in {:.0} s; {cards} cards before, {} after; written: {} new, {} changed, {} unchanged, {} rejected, {} removed",
        ran.name(),
        started.elapsed().as_secs_f64(),
        state.cards,
        written.inserted,
        written.changed,
        written.unchanged,
        written.rejected,
        written.removed
    )?;
    let states = store::states(pool).await?;
    writeln!(out, "{}", store::status_table(&config.catalogues, &states))?;
    Ok(())
}

/// The importer `catalogue import` runs: of the official files, or of `--from`: MusicBrainz, a
/// local directory holding one dump's files or a mirror URL; OpenStreetMap, a `.osm.pbf` file;
/// Wikidata, a dump file or URL; OpenAlex, a directory holding a snapshot's `data/jsonl/` tree or
/// another bucket URL; Podcast Index, the archive or its `.db`; software, `REGISTRY=FILE|URL` once
/// per registry replaced (`crates.io`, `f-droid`, its `entry.json`, `flathub`); Tranco, a list
/// file; GLEIF, a directory of its files (`lei2.csv[.zip]`, optionally `rr` and the mapping
/// files); Open Food Facts, a directory holding `products.csv[.gz]` and optionally the taxonomies
/// and delta files. Without `http.contact` only local files are read, and Tranco not at all.
fn importer_for(
    config: &Config,
    options: &ImportOptions<'_>,
) -> Result<std::sync::Arc<dyn pinakes_core::catalogue::run::Importer>> {
    use pinakes_core::catalogue::{
        fetch::Input, gleif, musicbrainz, openalex, openfoodfacts, osm, podcastindex, software,
        tranco, wikidata,
    };
    use std::sync::Arc;
    let catalogue = options.catalogue;
    let contact = &config.egress.contact;
    anyhow::ensure!(
        options.from.len() <= 1 || catalogue == Catalogue::Software,
        "--from is given once (software: once per registry)"
    );
    let from = options.from.first().map(String::as_str);
    Ok(match catalogue {
        Catalogue::Osm => {
            if from.is_none() && contact.is_empty() {
                bail!("set http.contact (or PINAKES__HTTP__CONTACT): OpenStreetMap's bulk files are read with the operator's contact");
            }
            Arc::new(osm::OsmImporter {
                input: match from {
                    // A URL is refused by the one `--from` rule's checks, and a valid one too:
                    // OpenStreetMap's `--from` names a local file.
                    Some(from) if pinakes_core::catalogue::fetch::from_url(from)?.is_some() => {
                        bail!("--from: the osm importer reads a local file (its downloads are the region's)")
                    }
                    Some(file) => osm::Input::Files(vec![PathBuf::from(file)]),
                    None => osm::Input::Region,
                },
                region: config.catalogues.osm.region.clone(),
                ..Default::default()
            })
        }
        Catalogue::Musicbrainz => {
            let source = match from {
                Some(from) => musicbrainz::Source::parse(from)?,
                None => musicbrainz::Source::official(),
            };
            if matches!(source, musicbrainz::Source::Mirror(_)) && contact.is_empty() {
                bail!("set http.contact (or PINAKES__HTTP__CONTACT): the dump mirror is asked with the operator's contact");
            }
            Arc::new(musicbrainz::MusicBrainz::new(source, contact)?.configured(config))
        }
        Catalogue::Wikidata => {
            if contact.is_empty() {
                bail!("set http.contact (or PINAKES__HTTP__CONTACT): Wikimedia is asked with the operator's contact");
            }
            let mut importer = wikidata::Wikidata::for_config(config);
            importer.from = from.map(wikidata::From::parse).transpose()?;
            importer.cli_limit = options.limit;
            Arc::new(importer)
        }
        Catalogue::Gleif => {
            let source = match from {
                Some(from) if pinakes_core::catalogue::fetch::from_url(from)?.is_some() => {
                    bail!("--from: the gleif importer reads a local directory of its files (its downloads are GLEIF's)")
                }
                Some(dir) => gleif::Source::Dir(PathBuf::from(dir)),
                None if contact.is_empty() => {
                    bail!("set http.contact (or PINAKES__HTTP__CONTACT): GLEIF's files are asked for with the operator's contact")
                }
                None => gleif::Source::Official,
            };
            Arc::new(gleif::Gleif::new(source, contact)?)
        }
        Catalogue::Openfoodfacts => {
            let source = match from {
                Some(from) if pinakes_core::catalogue::fetch::from_url(from)?.is_some() => {
                    bail!("--from: the openfoodfacts importer reads a local directory of its files (its downloads are the database's)")
                }
                Some(dir) => openfoodfacts::Source::Dir(PathBuf::from(dir)),
                None if contact.is_empty() => {
                    bail!("set http.contact (or PINAKES__HTTP__CONTACT): Open Food Facts' files are asked for with the operator's contact")
                }
                None => openfoodfacts::Source::Official,
            };
            Arc::new(openfoodfacts::OpenFoodFacts::new(source, contact)?)
        }
        Catalogue::Openalex | Catalogue::Podcastindex | Catalogue::Software | Catalogue::Tranco => {
            // Tranco reads homepages over the network whatever its list.
            let given = options.from;
            if contact.is_empty()
                && (catalogue == Catalogue::Tranco
                    || given.is_empty()
                    || given.iter().any(|f| f.contains("://"))
                    || catalogue == Catalogue::Software && given.len() < 3)
            {
                bail!("set http.contact (or PINAKES__HTTP__CONTACT): catalogue files are asked for with the operator's contact");
            }
            match catalogue {
                Catalogue::Openalex => {
                    let base = Input::parse(from.unwrap_or(openalex::BUCKET))?;
                    Arc::new(openalex::OpenAlex::new(base, contact)?)
                }
                Catalogue::Podcastindex => {
                    let input = Input::parse(from.unwrap_or(podcastindex::DATABASE))?;
                    Arc::new(podcastindex::PodcastIndex::new(input, contact)?.configured(config))
                }
                Catalogue::Software => {
                    let mut sources = software::Sources::official();
                    for given in given {
                        let (name, file) = given.split_once('=').context(
                            "software's --from is REGISTRY=FILE|URL (crates.io, f-droid or flathub)",
                        )?;
                        let registry = software::Registry::parse(name)
                            .context("software's registries are crates.io, f-droid and flathub")?;
                        let input = Input::parse(file)?;
                        match registry {
                            software::Registry::Crates => sources.crates = input,
                            software::Registry::FDroid => sources.fdroid = input,
                            software::Registry::Flathub => sources.flathub = input,
                        }
                    }
                    Arc::new(software::Software::new(sources, contact)?)
                }
                _ => {
                    let list = match from {
                        Some(from) => tranco::ListSource::Given(Input::parse(from)?),
                        None => tranco::ListSource::Official,
                    };
                    let egress = pinakes_core::resolver::egress::Egress::new(config.egress.clone());
                    let importer = tranco::Tranco::new(list, egress, contact)?;
                    Arc::new(match options.reads {
                        Some(n) => importer.reads(n),
                        None => importer,
                    })
                }
            }
        }
    })
}

/// `catalogue import NAME --update --since T`: the position moves to `T`, as the first step of the
/// run under the catalogue's lock (`run::run_once_with`), so a daemon's run is never changed under
/// it and none starts between the move and the update. What else the position holds (a limit)
/// stays; an update cut off earlier is set aside (it would read from the old position), and a full
/// import an update asked for is no longer asked for. Refused while one asked for with
/// `--request` waits (it runs first). Refused before a first full import has finished (the
/// catalogue must be imported first) and while a full import is under way.
async fn move_position(
    pool: &sqlx::PgPool,
    catalogue: Catalogue,
    since: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    use pinakes_core::catalogue::store;
    let state = store::ensure_state(pool, catalogue).await?;
    if state.last_import_at.is_none() {
        bail!("catalogue {catalogue} has no finished full import: run catalogue import {catalogue} first");
    }
    // The asked-for import runs first (the runner's next step), and its end sets the position.
    if state.import_requested.as_deref() == Some(pinakes_core::catalogue::run::REQUESTED) {
        bail!("catalogue {catalogue}: a full import is asked for (catalogue import {catalogue} --request); --since waits until it has run");
    }
    let moved = sqlx::query("UPDATE catalogue_state SET position=coalesce(position,'{}'::jsonb)||jsonb_build_object('time',$2::text,'import',false),import_requested=CASE WHEN import_requested=$3 THEN import_requested END,run=CASE WHEN run='update' THEN NULL ELSE run END,cursor=CASE WHEN run='update' THEN NULL ELSE cursor END,updated_at=now() WHERE catalogue=$1 AND (run IS NULL OR run='update')")
        .bind(catalogue.name())
        .bind(since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .bind(pinakes_core::catalogue::run::REQUESTED)
        .execute(pool)
        .await?
        .rows_affected();
    if moved == 0 {
        bail!("catalogue {catalogue}: a full import is under way; --since waits until it has finished");
    }
    Ok(())
}
/// The drop's first part, under the catalogue's lock: its cards and state row.
async fn drop_held(
    pool: &sqlx::PgPool,
    catalogue: Catalogue,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    // A line per million cards, so a long drop shows it is moving.
    let mut shown = 0;
    let dropped = pinakes_core::catalogue::store::drop_catalogue(pool, catalogue, |n| {
        if n >= shown + 1_000_000 {
            shown = n;
            let _ = writeln!(out, "dropped {n} cards of catalogue {catalogue} so far");
        }
    })
    .await?;
    writeln!(
        out,
        "dropped {dropped} cards of catalogue {catalogue}; its state is reset"
    )?;
    Ok(())
}
/// The drop's last part: the catalogue's directory of downloads and temporary files
/// (`catalogues.dir/<name>`), removed only while `lock` is still held (checked just before: a
/// removal once begun can't be cut off, and an importer may hold the lock once it is lost).
async fn remove_work_dir(
    lock: &mut pinakes_core::catalogue::run::SessionLock,
    config: &Config,
    catalogue: Catalogue,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    if lock.check(pinakes_core::locks::LOCK_CHECK).await == pinakes_core::locks::Check::Gone {
        return Err(pinakes_core::catalogue::run::CatalogueLockLost.into());
    }
    // Named in full: a relative `catalogues.dir` is relative to this command's working directory.
    let dir = std::path::absolute(config.catalogues.work_dir(catalogue))?;
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => writeln!(out, "removed {}", dir.display())?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            writeln!(out, "no directory {} to remove", dir.display())?
        }
        Err(error) => {
            return Err(error).with_context(|| format!("remove {}", dir.display()));
        }
    }
    Ok(())
}
/// `pinakesd reindex`: with the daemon stopped (it takes the instance lock), build the text index
/// in `search.index_dir` from the database into a new generation, switch to it and remove the
/// old one, printing the progress.
async fn reindex(config: Option<PathBuf>) -> Result<()> {
    let config = Config::load(config.as_deref())?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&config.database_url)
        .await?;
    migrate(&pool).await?;
    let _lock = pinakes_core::locks::own_database(&pool)
        .await
        .context("reindex runs while the daemon is stopped")?;
    let dir = PathBuf::from(&config.search.index_dir);
    println!("building the text index in {}", dir.display());
    let started = std::time::Instant::now();
    let catalogues: Vec<String> = config
        .catalogues
        .enabled_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let units = pinakes_core::search_index::reindex(&pool, &dir, &catalogues, |n| {
        println!("{n} units and cards")
    })
    .await?;
    println!(
        "text index built: {units} units in {} s",
        started.elapsed().as_secs()
    );
    Ok(())
}

fn warn_admin_listener(address: std::net::SocketAddr) {
    if !address.ip().is_loopback() {
        tracing::warn!(admin_listen=%address, "admin listener is not loopback; bearer authentication is required, use TLS at the network edge");
    }
}

/// The `Host` check keeps browser pages off the admin listener, not other programs on this
/// machine: without `admin_token` any of them can read it and curate groups through it.
fn warn_admin_without_token(address: std::net::SocketAddr, token: bool) {
    if !token {
        tracing::warn!(admin_listen=%address, "admin listener has no admin_token; any process on this machine can use it, set PINAKES__ADMIN_TOKEN");
    }
}

/// The daemon's JSON log: `filter` (`RUST_LOG`, else the default), except that the MCP library
/// logs nothing below warn and SQLx's PostgreSQL option/pgpass parser logs nothing below error
/// whatever the filter says. rmcp logs whole requests and results at debug and trace, and
/// notifications at info: a tool's arguments, such as a private calendar URL, before any
/// validation; sqlx-postgres logs unrecognized connect parameter keys and values and malformed
/// `.pgpass` lines at warn.
///
/// Both filters are layers of their own, so they decide for the whole subscriber. A filter
/// attached to the output layer alone (`with_filter`) keeps its verdict per thread until the
/// event arrives: a question that no event follows (a library asking whether a record would be
/// logged) leaves a refusal behind, and the next line on that thread is dropped.
fn subscriber<W>(
    filter: tracing_subscriber::EnvFilter,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    use tracing_subscriber::layer::SubscriberExt as _;
    let quiet_dependencies = tracing_subscriber::filter::filter_fn(|meta| {
        let target = meta.target();
        if target == "rmcp" || target.starts_with("rmcp::") {
            return *meta.level() <= tracing::Level::WARN;
        }
        if target == "sqlx_postgres::options" || target.starts_with("sqlx_postgres::options::") {
            return *meta.level() <= tracing::Level::ERROR;
        }
        true
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(quiet_dependencies)
        .with(tracing_subscriber::fmt::layer().json().with_writer(writer))
}

enum Command {
    Serve,
    Migrate,
    Reextract(Vec<String>),
    /// `catalogue status` or `catalogue drop NAME`.
    Catalogue(CatalogueCommand),
    /// `reindex`: build the text index from the database and switch to it.
    Reindex,
    Print(String),
    /// `parse-worker <cpu seconds>`: the HTML parse worker the daemon runs itself in.
    ParseWorker(u64),
    /// `healthcheck`: `GET /healthz` on the configured admin listener (the image's
    /// `HEALTHCHECK`, which has no HTTP client of its own).
    Healthcheck,
}
#[derive(Clone, Debug, PartialEq)]
enum CatalogueCommand {
    Status,
    Drop(Catalogue),
    /// `catalogue import NAME [--from DIR|FILE|URL] [--limit N] [--reads N] [--update [--since TIME]] [--force] | --request`.
    Import {
        catalogue: Catalogue,
        /// Local files or directories, or URLs, in place of the official files (software: one
        /// per registry, `REGISTRY=FILE|URL`).
        from: Vec<String>,
        /// MusicBrainz and Wikidata: the card limit.
        limit: Option<u64>,
        /// Tranco: at most this many homepages read.
        reads: Option<u64>,
        update: bool,
        /// Only ask the daemon for a full import (`--request`).
        request: bool,
        /// A `--limit` below the cards stored (`--force`).
        force: bool,
        /// Where an update reads the changes from (Wikidata, with `--update`).
        since: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// `catalogue allow-shrink NAME`: the next full import may remove what it did not read.
    AllowShrink(Catalogue),
    /// `catalogue clear-refusal NAME`: the importer reads what it refused again.
    ClearRefusal(Catalogue),
}
/// How long the joins task waits before its next drain after one that checked `drained` rows:
/// none after a full batch; a second while a catalogue is joined; ten minutes with none to join
/// (every catalogue off, or OpenStreetMap alone, which is never joined), so the checks a drop, a
/// failed check or an OSM write marks are still made, a few at a time.
fn join_pause(drained: i64, nothing_joined: bool) -> Option<Duration> {
    if drained == JOIN_BATCH {
        return None;
    }
    Some(if nothing_joined {
        Duration::from_secs(600)
    } else {
        Duration::from_secs(1)
    })
}
/// How long `pinakesd healthcheck` waits for the admin listener's answer, all of it.
const HEALTHCHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// `GET /healthz` on the admin listener of the configuration at `config` (and the environment):
/// an error, so a non-zero exit, unless it answers 200. A listener on every address is asked on
/// loopback. Without `--config` (the image's `HEALTHCHECK`), a configuration that is only valid
/// with its file still names its admin listener: `PINAKES__ADMIN_LISTEN`, else the default.
async fn healthcheck(config: Option<&std::path::Path>) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let admin_listen = match (Config::load(config), config) {
        (Ok(config), _) => config.admin_listen,
        (Err(_), None) => std::env::var("PINAKES__ADMIN_LISTEN")
            .unwrap_or_else(|_| Config::default().admin_listen),
        (Err(error), Some(_)) => return Err(error),
    };
    let mut address: std::net::SocketAddr = admin_listen.parse().context("invalid admin_listen")?;
    if address.ip().is_unspecified() {
        address.set_ip(match address {
            std::net::SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            std::net::SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    let ask = async {
        let mut stream = tokio::net::TcpStream::connect(address).await?;
        let request = format!(
            "GET {} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n",
            api::HEALTHZ
        );
        stream.write_all(request.as_bytes()).await?;
        let mut answer = Vec::new();
        stream.take(4096).read_to_end(&mut answer).await?;
        anyhow::Ok(answer)
    };
    let answer = tokio::time::timeout(HEALTHCHECK_TIMEOUT, ask)
        .await
        .context("the admin listener did not answer in time")?
        .with_context(|| format!("the admin listener at {address} did not answer"))?;
    let status = String::from_utf8_lossy(&answer)
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1).map(str::to_owned))
        .unwrap_or_default();
    anyhow::ensure!(status == "200", "{} answered {status:?}", api::HEALTHZ);
    println!("healthy");
    Ok(())
}
/// Options in any position; every other word after `reextract` is a route, checked here, before
/// any config is read or database touched.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<(Option<PathBuf>, Command)> {
    let mut args = args.into_iter().peekable();
    let (mut config, mut command) = (None, Command::Serve);
    let mut routes: Option<Vec<String>> = None;
    let mut catalogue = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "catalogue" if routes.is_none() => {
                let what = args.next().unwrap_or_default();
                catalogue = Some(match what.as_str() {
                    "status" => CatalogueCommand::Status,
                    "drop" | "allow-shrink" | "clear-refusal" => {
                        let name = args
                            .next()
                            .with_context(|| format!("catalogue {what} requires a catalogue name"))?;
                        let catalogue = Catalogue::parse(&name).with_context(|| {
                            format!(
                                "unknown catalogue {name:?}: one of {}",
                                Catalogue::ALL.map(Catalogue::name).join(", ")
                            )
                        })?;
                        match what.as_str() {
                            "drop" => CatalogueCommand::Drop(catalogue),
                            "allow-shrink" => CatalogueCommand::AllowShrink(catalogue),
                            _ => CatalogueCommand::ClearRefusal(catalogue),
                        }
                    }
                    "import" => {
                        let name = args.next().context("catalogue import requires a catalogue name")?;
                        let catalogue = Catalogue::parse(&name).with_context(|| {
                            format!(
                                "unknown catalogue {name:?}: one of {}",
                                Catalogue::ALL.map(Catalogue::name).join(", ")
                            )
                        })?;
                        let (mut from, mut limit, mut reads, mut update, mut request, mut force) =
                            (Vec::new(), None, None, false, false, false);
                        let mut since = None;
                        while let Some(option) = args.next() {
                            match option.as_str() {
                                "--from" => from.push(args.next().context("--from requires a file, a directory or a URL")?),
                                "--limit" => {
                                    let n: u64 = args
                                        .next()
                                        .and_then(|n| n.parse().ok())
                                        .filter(|n| *n >= 1)
                                        .context("--limit requires a whole number of at least 1")?;
                                    limit = Some(n);
                                }
                                "--reads" => {
                                    let n: u64 = args
                                        .next()
                                        .and_then(|n| n.parse().ok())
                                        .filter(|n| *n >= 1)
                                        .context("--reads requires a whole number of at least 1")?;
                                    reads = Some(n);
                                }
                                "--update" => update = true,
                                "--request" => request = true,
                                "--force" => force = true,
                                "--since" => {
                                    let at = args
                                        .next()
                                        .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
                                        .context("--since requires a time (RFC 3339, such as 2026-11-25T10:00:00Z)")?;
                                    let at = at.with_timezone(&chrono::Utc);
                                    // A time to come would hold every update until then.
                                    anyhow::ensure!(
                                        at <= chrono::Utc::now(),
                                        "--since takes a time that has passed"
                                    );
                                    since = Some(at);
                                }
                                "--config" => {
                                    config = Some(PathBuf::from(
                                        args.next().context("--config requires a TOML path")?,
                                    ))
                                }
                                other => bail!("unknown argument {other} for catalogue import"),
                            }
                        }
                        anyhow::ensure!(
                            !request || (from.is_empty() && limit.is_none() && reads.is_none() && !update && !force),
                            "catalogue import --request takes no other option"
                        );
                        // Only MusicBrainz's and Wikidata's --limit remove stored cards (below
                        // the cards stored); the other importers have nothing --force would allow.
                        anyhow::ensure!(
                            !force || matches!(catalogue, Catalogue::Musicbrainz | Catalogue::Wikidata),
                            "--force applies to catalogue import musicbrainz and wikidata only (a --limit below the cards stored); catalogue {catalogue} takes no --force"
                        );
                        anyhow::ensure!(
                            reads.is_none() || catalogue == Catalogue::Tranco,
                            "--reads is Tranco's (at most N homepages read); catalogue {catalogue} takes no --reads"
                        );
                        // OpenStreetMap: `--from` a PBF file to import; updates read upstream.
                        anyhow::ensure!(
                            catalogue != Catalogue::Osm || (limit.is_none() && !(update && !from.is_empty())),
                            "catalogue import osm takes --from FILE (a .osm.pbf) for a full import; --update reads the region's change files and takes no --from; there is no --limit (use catalogues.osm.region)"
                        );
                        // A card limit is MusicBrainz's and Wikidata's: the other catalogues read
                        // their whole files.
                        anyhow::ensure!(
                            limit.is_none() || matches!(catalogue, Catalogue::Musicbrainz | Catalogue::Wikidata),
                            "--limit (cards) is MusicBrainz's and Wikidata's; catalogue {catalogue} reads its whole file{}",
                            if catalogue == Catalogue::Tranco { " (--reads N reads at most N homepages)" } else { "" }
                        );
                        anyhow::ensure!(
                            since.is_none() || (update && catalogue == Catalogue::Wikidata),
                            "--since goes with catalogue import wikidata --update"
                        );
                        // A Wikidata update reads the recent changes, never a file, and a new
                        // limit is a full import of its own (it removes the cards past it).
                        anyhow::ensure!(
                            !(update && !from.is_empty() && catalogue == Catalogue::Wikidata),
                            "catalogue import wikidata --update reads the recent changes: --from goes with a full import"
                        );
                        anyhow::ensure!(
                            !(update && limit.is_some() && catalogue == Catalogue::Wikidata),
                            "catalogue import wikidata --update keeps the catalogue's limit: --limit goes with a full import"
                        );
                        CatalogueCommand::Import {
                            catalogue,
                            from,
                            limit,
                            reads,
                            update,
                            request,
                            force,
                            since,
                        }
                    }
                    _ => bail!("catalogue takes status, drop NAME, import NAME, allow-shrink NAME or clear-refusal NAME"),
                });
            }
            "--config" => {
                config = Some(PathBuf::from(
                    args.next().context("--config requires a TOML path")?,
                ))
            }
            "--migrate" => command = Command::Migrate,
            "parse-worker" => {
                let secs = args.next().and_then(|s| s.parse().ok()).unwrap_or(1);
                return Ok((config, Command::ParseWorker(secs)));
            }
            "reextract" => routes = Some(vec![]),
            "reindex" if routes.is_none() => command = Command::Reindex,
            "healthcheck" if routes.is_none() => command = Command::Healthcheck,
            "--openapi" => {
                return Ok((
                    config,
                    Command::Print(serde_json::to_string_pretty(&api::openapi_snapshot())?),
                ))
            }
            "--help" => {
                return Ok((
                    config,
                    Command::Print(
                        "pinakesd [--config PATH] [--migrate | --openapi | healthcheck | reindex | reextract ROUTE…|all|also-on | catalogue status | catalogue drop NAME | catalogue allow-shrink NAME | catalogue clear-refusal NAME | catalogue import NAME [--from FILE|DIR|URL]… [--limit N] [--reads N] [--update [--since TIME]] [--force] | catalogue import NAME --request | parse-worker SECS] (catalogue import: --limit and --force are musicbrainz's and wikidata's, --reads tranco's, --since wikidata's with --update; osm takes none of them)"
                            .into(),
                    ),
                ))
            }
            other if other.starts_with('-') => bail!("unknown argument {arg}"),
            _ => match &mut routes {
                Some(routes) => routes.push(arg),
                None => bail!("unknown argument {arg}"),
            },
        }
    }
    if let Some(catalogue) = catalogue {
        anyhow::ensure!(
            matches!(command, Command::Serve) && routes.is_none(),
            "catalogue runs alone, not with --migrate, healthcheck or reextract"
        );
        command = Command::Catalogue(catalogue);
    }
    if let Some(routes) = routes {
        anyhow::ensure!(
            matches!(command, Command::Serve),
            "reextract runs alone, not with --migrate"
        );
        queue::check_routes(&routes)?;
        command = Command::Reextract(routes);
    }
    Ok((config, command))
}

#[cfg(test)]
mod tests {
    /// The joins task never stops draining: a full batch goes on at once, a short one waits a
    /// second while a catalogue is joined and ten minutes while none is.
    #[test]
    fn the_joins_task_keeps_draining_with_nothing_to_join() {
        use std::time::Duration;
        assert_eq!(super::join_pause(super::JOIN_BATCH, true), None);
        assert_eq!(super::join_pause(3, false), Some(Duration::from_secs(1)));
        assert_eq!(super::join_pause(0, true), Some(Duration::from_secs(600)));
    }

    /// `parse-worker SECS` is the parse worker, whatever else is on the line.
    #[test]
    fn parse_worker_takes_its_cpu_seconds() {
        let parse = |a: &[&str]| super::parse_args(a.iter().map(|s| s.to_string()));
        let (_, command) = parse(&["--config", "x.toml", "parse-worker", "3"]).unwrap();
        assert!(matches!(command, super::Command::ParseWorker(3)));
        let (_, command) = parse(&["parse-worker"]).unwrap();
        assert!(matches!(command, super::Command::ParseWorker(1)));
    }
    #[test]
    fn options_parse_in_any_position_and_routes_are_checked_first() {
        let parse = |a: &[&str]| super::parse_args(a.iter().map(|s| s.to_string()));
        for args in [
            &["reextract", "all", "--config", "x.toml"][..],
            &["--config", "x.toml", "reextract", "all"],
        ] {
            let (config, command) = parse(args).unwrap();
            assert_eq!(config.as_deref(), Some(std::path::Path::new("x.toml")));
            assert!(matches!(command, super::Command::Reextract(r) if r == ["all"]));
        }
        let (config, command) = parse(&["healthcheck", "--config", "x.toml"]).unwrap();
        assert_eq!(config.as_deref(), Some(std::path::Path::new("x.toml")));
        assert!(matches!(command, Command::Healthcheck));
        assert!(parse(&["reextract", "healthcheck"]).is_err());
        let (_, command) = parse(&["reextract", "also-on"]).unwrap();
        assert!(matches!(command, Command::Reextract(routes) if routes == ["also-on"]));
        let (_, command) = parse(&["reextract", "web", "--config", "x.toml", "osm"]).unwrap();
        assert!(matches!(command, super::Command::Reextract(r) if r == ["web", "osm"]));
        let (config, command) = parse(&["catalogue", "drop", "osm", "--config", "x.toml"]).unwrap();
        assert_eq!(config.as_deref(), Some(std::path::Path::new("x.toml")));
        assert!(matches!(
            command,
            Command::Catalogue(CatalogueCommand::Drop(Catalogue::Osm))
        ));
        let (config, command) = parse(&[
            "catalogue",
            "import",
            "musicbrainz",
            "--from",
            "/tmp/dump",
            "--limit",
            "500",
            "--update",
            "--config",
            "x.toml",
        ])
        .unwrap();
        assert_eq!(config.as_deref(), Some(std::path::Path::new("x.toml")));
        assert_eq!(
            match command {
                Command::Catalogue(c) => c,
                _ => panic!("not a catalogue command"),
            },
            CatalogueCommand::Import {
                catalogue: Catalogue::Musicbrainz,
                from: vec!["/tmp/dump".into()],
                limit: Some(500),
                reads: None,
                update: true,
                request: false,
                force: false,
                since: None,
            }
        );
        let (_, command) = parse(&["catalogue", "import", "osm", "--from", "a.osm.pbf"]).unwrap();
        assert!(matches!(
            command,
            Command::Catalogue(CatalogueCommand::Import { catalogue: Catalogue::Osm, ref from, update: false, .. }) if from[..] == ["a.osm.pbf"]
        ));
        let (_, command) = parse(&["catalogue", "import", "osm", "--update"]).unwrap();
        assert!(matches!(
            command,
            Command::Catalogue(CatalogueCommand::Import {
                catalogue: Catalogue::Osm,
                ref from,
                update: true,
                ..
            }) if from.is_empty()
        ));
        let (_, command) = parse(&["catalogue", "import", "musicbrainz", "--request"]).unwrap();
        assert!(matches!(
            command,
            Command::Catalogue(CatalogueCommand::Import { request: true, .. })
        ));
        for bad in [
            &["catalogue", "import"][..],
            &["catalogue", "import", "osm", "--limit", "5"],
            &[
                "catalogue",
                "import",
                "osm",
                "--update",
                "--from",
                "a.osc.gz",
            ],
            &["catalogue", "import", "musicbrainz", "--limit", "0"],
            &["catalogue", "import", "musicbrainz", "--limit"],
            &["catalogue", "import", "musicbrainz", "--bogus"],
            &[
                "catalogue",
                "import",
                "musicbrainz",
                "--request",
                "--update",
            ],
            &["catalogue", "import", "openalex", "--force"],
            &["catalogue", "import", "podcastindex", "--force"],
            &["catalogue", "import", "software", "--update", "--force"],
            &["catalogue", "import", "tranco", "--reads", "5", "--force"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(parse(&[
            "catalogue",
            "import",
            "musicbrainz",
            "--limit",
            "5",
            "--force"
        ])
        .is_ok());
        let (_, command) = parse(&["--config", "x.toml", "catalogue", "status"]).unwrap();
        assert!(matches!(
            command,
            Command::Catalogue(CatalogueCommand::Status)
        ));
        let (_, command) = parse(&["catalogue", "allow-shrink", "musicbrainz"]).unwrap();
        assert!(matches!(
            command,
            Command::Catalogue(CatalogueCommand::AllowShrink(Catalogue::Musicbrainz))
        ));
        let (_, command) = parse(&["catalogue", "clear-refusal", "podcastindex"]).unwrap();
        assert!(matches!(
            command,
            Command::Catalogue(CatalogueCommand::ClearRefusal(Catalogue::Podcastindex))
        ));
        let (_, command) = parse(&[
            "catalogue",
            "import",
            "software",
            "--from",
            "crates.io=/d.tgz",
            "--update",
            "--from",
            "flathub=https://x.example/a.xml.gz",
        ])
        .unwrap();
        let Command::Catalogue(command) = command else {
            panic!("not a catalogue command")
        };
        assert_eq!(
            command,
            CatalogueCommand::Import {
                catalogue: Catalogue::Software,
                from: vec![
                    "crates.io=/d.tgz".into(),
                    "flathub=https://x.example/a.xml.gz".into()
                ],
                limit: None,
                reads: None,
                update: true,
                request: false,
                force: false,
                since: None,
            }
        );
        // Tranco's homepage reads are `--reads`; a card `--limit` is MusicBrainz's and Wikidata's.
        let (_, command) = parse(&["catalogue", "import", "tranco", "--reads", "50"]).unwrap();
        assert!(matches!(
            command,
            Command::Catalogue(CatalogueCommand::Import {
                limit: None,
                reads: Some(50),
                ..
            })
        ));
        for bad in [
            &["catalogue", "import"][..],
            &["catalogue", "import", "nope"],
            &["catalogue", "import", "tranco", "--reads", "0"],
            &["catalogue", "import", "tranco", "--reads"],
            &["catalogue", "import", "tranco", "--limit", "5"],
            &["catalogue", "import", "openalex", "--limit", "5"],
            &["catalogue", "import", "musicbrainz", "--reads", "5"],
            &["catalogue", "import", "osm", "--force"],
            &["catalogue", "import", "tranco", "--reads", "5", "--request"],
            &["catalogue", "import", "openalex", "--from"],
            &["catalogue", "status", "--update"],
            &["--from", "x", "catalogue", "import", "openalex"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        for bad in [
            &["reextract"][..],
            &["reextract", "nonsense"],
            &["reextract", "all", "--migrate"],
            &["stray"],
            &["--bogus"],
            &["catalogue"],
            &["catalogue", "drop"],
            &["catalogue", "drop", "wikipedia"],
            &["catalogue", "allow-shrink"],
            &["catalogue", "list"],
            &["catalogue", "import"],
            &["catalogue", "import", "atlas"],
            &["catalogue", "import", "osm", "--from"],
            &["catalogue", "update", "osm"],
            &["catalogue", "import", "nope"],
            &["catalogue", "import", "wikidata", "--limit", "0"],
            &["catalogue", "import", "wikidata", "--limit", "x"],
            &[
                "catalogue",
                "import",
                "musicbrainz",
                "--update",
                "--since",
                "2026-11-25T10:00:00Z",
            ],
            &[
                "catalogue",
                "import",
                "wikidata",
                "--since",
                "2026-11-25T10:00:00Z",
            ],
            &["catalogue", "update", "wikidata", "--from", "x.json.bz2"],
            &["catalogue", "update", "wikidata", "--since", "yesterday"],
            &[
                "catalogue",
                "import",
                "wikidata",
                "--update",
                "--since",
                "2999-01-01T00:00:00Z",
            ],
            &[
                "catalogue",
                "import",
                "wikidata",
                "--update",
                "--from",
                "/tmp/x.json.bz2",
            ],
            &[
                "catalogue",
                "import",
                "wikidata",
                "--update",
                "--limit",
                "5",
            ],
            &["catalogue", "status", "--from", "x"],
            &["--limit", "3", "catalogue", "import", "wikidata"],
            &["catalogue", "status", "--migrate"],
            &["catalogue", "status", "reextract", "all"],
            &["reextract", "all", "catalogue", "status"],
            &["healthcheck", "catalogue", "status"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
    /// `catalogue import wikidata [--from F] [--limit N]` and `--update --since T`.
    #[test]
    fn catalogue_import_takes_wikidata_s_options() {
        let parse = |a: &[&str]| super::parse_args(a.iter().map(|s| s.to_string()));
        let (config, command) = parse(&[
            "catalogue",
            "import",
            "wikidata",
            "--from",
            "x.json.bz2",
            "--limit",
            "50",
            "--config",
            "c.toml",
        ])
        .unwrap();
        assert_eq!(config.as_deref(), Some(std::path::Path::new("c.toml")));
        assert!(matches!(
            command,
            super::Command::Catalogue(super::CatalogueCommand::Import { catalogue: super::Catalogue::Wikidata, ref from, limit: Some(50), update: false, since: None, .. }) if from[..] == ["x.json.bz2"]
        ));
        let (_, command) = parse(&[
            "catalogue",
            "import",
            "wikidata",
            "--update",
            "--since",
            "2026-11-25T10:00:00Z",
        ])
        .unwrap();
        let super::Command::Catalogue(super::CatalogueCommand::Import {
            update: true,
            since: Some(at),
            ..
        }) = command
        else {
            panic!()
        };
        assert_eq!(at.to_rfc3339(), "2026-11-25T10:00:00+00:00");
    }
    use super::*;
    use std::{
        io::Write,
        sync::{Arc, Mutex},
    };
    #[derive(Clone)]
    struct LogWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    /// Whatever RUST_LOG says, the MCP library's request, result and notification logs (which
    /// carry a tool's arguments) stay out; its warnings and the daemon's own debug logs stay in.
    #[test]
    fn mcp_payloads_are_never_logged() {
        for env in [
            "debug",
            "trace",
            "rmcp=trace",
            "rmcp::service=debug,pinakes_core=debug",
        ] {
            let output = Arc::new(Mutex::new(Vec::new()));
            let writer = LogWriter(output.clone());
            let filter = tracing_subscriber::EnvFilter::new(env);
            tracing::subscriber::with_default(subscriber(filter, move || writer.clone()), || {
                let request = "CallToolRequest { arguments: {\"url\": \"https://calendar.example/private/s3cret.ics\"} }";
                // The calls rmcp makes (service.rs, the streamable HTTP server), by its targets.
                tracing::debug!(target: "rmcp::service", id = 1, request, "received request");
                tracing::debug!(target: "rmcp::service", id = 1, result = request, "response message");
                tracing::info!(target: "rmcp::service", notification = request, "received notification");
                tracing::trace!(target: "rmcp::transport::streamable_http_server::tower", message = request);
                tracing::trace!(target: "rmcp", message = request);
                tracing::warn!(target: "rmcp::service", "mcp warning stays");
                tracing::debug!(target: "pinakes_core::agents", "own debug stays");
            });
            let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
            assert!(!logs.contains("s3cret"), "{env}: {logs}");
            assert!(logs.contains("mcp warning stays"), "{env}: {logs}");
            assert_eq!(
                logs.contains("own debug stays"),
                env != "rmcp=trace",
                "{env}: {logs}"
            );
        }
    }
    /// Whatever RUST_LOG says, SQLx option parsing warnings/debugs never reach the daemon logs.
    #[test]
    fn sqlx_option_values_are_never_logged() {
        use std::str::FromStr;
        for env in [
            "pinakes=info,pinakes_core=info,sqlx=warn",
            "sqlx=trace",
            "trace",
        ] {
            let output = Arc::new(Mutex::new(Vec::new()));
            let writer = LogWriter(output.clone());
            let filter = tracing_subscriber::EnvFilter::new(env);
            tracing::subscriber::with_default(subscriber(filter, move || writer.clone()), || {
                let _ = sqlx::postgres::PgConnectOptions::from_str(
                    "postgresql://host/pinakes?sslpassword=CANARY_SQLX_VALUE",
                );
                tracing::warn!(
                    target: "sqlx_postgres::options::pgpass",
                    line = "CANARY_PGPASS_VALUE",
                    "Malformed line in pgpass file"
                );
                tracing::warn!(target: "sqlx::query", "sqlx query warning stays");
            });
            let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
            assert!(!logs.contains("CANARY_SQLX_VALUE"), "{env}: {logs}");
            assert!(!logs.contains("CANARY_PGPASS_VALUE"), "{env}: {logs}");
            assert!(logs.contains("sqlx query warning stays"), "{env}: {logs}");
        }
    }
    /// The tasks of a supervision test: `quiet` run until shutdown, as the daemon's loops do.
    fn quiet(tasks: &mut Tasks, name: &'static str, shutdown: &watch::Receiver<bool>) {
        let mut shutdown = shutdown.clone();
        tasks.spawn(name, async move {
            let _ = shutdown.changed().await;
        });
    }
    /// A background task that ends by itself, or panics, stops the daemon with an error that
    /// names it, after the other tasks were told to stop; a worker that ends does too. A task
    /// whose feature is off may end, and a stop signal is a clean stop.
    #[tokio::test]
    async fn a_background_task_that_ends_stops_the_daemon() {
        let grace = Duration::from_secs(5);
        let never = std::future::pending::<()>;
        for early in ["returns", "panics", "worker"] {
            let (stop, shutdown) = watch::channel(false);
            let mut tasks = Tasks::default();
            let mut workers = tokio::task::JoinSet::new();
            quiet(&mut tasks, "grouping", &shutdown);
            let mut seen = shutdown.clone();
            workers.spawn(async move {
                if early != "worker" {
                    let _ = seen.changed().await;
                }
            });
            match early {
                "returns" => tasks.spawn("ingestion", async {}),
                "panics" => tasks.spawn("ingestion", async { panic!("ingestion panicked") }),
                _ => {}
            }
            let stopped = shutdown.clone();
            let error = supervise(never(), never(), tasks, workers, stop, grace)
                .await
                .unwrap_err()
                .to_string();
            let name = if early == "worker" {
                "queue worker"
            } else {
                "ingestion"
            };
            assert_eq!(error, format!("{name} ended before shutdown"), "{early}");
            assert!(
                *stopped.borrow(),
                "{early}: the other tasks were told to stop"
            );
        }
        // A task whose feature is off ends at once; the daemon runs on until its signal.
        let (stop, shutdown) = watch::channel(false);
        let mut tasks = Tasks::default();
        quiet(&mut tasks, "grouping", &shutdown);
        tasks.spawn_optional("also-on", async {});
        let signal = tokio::time::sleep(Duration::from_millis(200));
        let started = std::time::Instant::now();
        supervise(
            signal,
            never(),
            tasks,
            tokio::task::JoinSet::new(),
            stop,
            grace,
        )
        .await
        .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(200));
        // But its panic stops the daemon.
        let (stop, _shutdown) = watch::channel(false);
        let mut tasks = Tasks::default();
        tasks.spawn_optional("also-on", async { panic!("also-on panicked") });
        let error = supervise(
            never(),
            never(),
            tasks,
            tokio::task::JoinSet::new(),
            stop,
            grace,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "also-on ended before shutdown");
    }
    /// A task that panics while it stops makes the stop a failure.
    #[tokio::test]
    async fn a_panic_while_stopping_is_a_failure() {
        let (stop, shutdown) = watch::channel(false);
        let mut tasks = Tasks::default();
        let mut seen = shutdown.clone();
        tasks.spawn("maintenance", async move {
            let _ = seen.changed().await;
            panic!("maintenance panicked while stopping");
        });
        let error = supervise(
            async {},
            std::future::pending(),
            tasks,
            tokio::task::JoinSet::new(),
            stop,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "maintenance panicked while stopping");
    }
    /// Shutdown waits for the tasks no longer than its grace: one that does not stop is left.
    #[tokio::test]
    async fn shutdown_waits_no_longer_than_its_grace() {
        let (stop, _shutdown) = watch::channel(false);
        let mut tasks = Tasks::default();
        tasks.spawn("stuck", std::future::pending::<()>());
        let started = std::time::Instant::now();
        supervise(
            async {},
            std::future::pending(),
            tasks,
            tokio::task::JoinSet::new(),
            stop,
            Duration::from_millis(300),
        )
        .await
        .unwrap();
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(300) && waited < Duration::from_secs(5));
    }
    /// A daemon that has lost its instance lock gives its tasks `LOST_GRACE`, not the
    /// shutdown grace: a worker in the middle of a batch is cut off there. A task that ends
    /// with the lock held leaves the full grace.
    #[tokio::test]
    async fn a_lost_instance_lock_cuts_the_grace_short() {
        let grace = Duration::from_secs(4);
        let lost = pinakes_core::locks::LOST_GRACE;
        assert!(lost + Duration::from_millis(1500) < grace);
        for (ended, least, most) in [
            (INSTANCE_LOCK, lost, lost + Duration::from_millis(1500)),
            ("ingestion", grace, grace + Duration::from_secs(2)),
        ] {
            let (stop, _shutdown) = watch::channel(false);
            let mut tasks = Tasks::default();
            let lock_lost: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> =
                if ended == INSTANCE_LOCK {
                    Box::pin(async {})
                } else {
                    tasks.spawn(ended, async {});
                    Box::pin(std::future::pending())
                };
            // A worker whose batch does not end.
            let mut workers = tokio::task::JoinSet::new();
            workers.spawn(std::future::pending::<()>());
            let started = std::time::Instant::now();
            let stop_signal = std::future::pending::<()>();
            let error = supervise(stop_signal, lock_lost, tasks, workers, stop, grace)
                .await
                .unwrap_err();
            let waited = started.elapsed();
            assert_eq!(error.to_string(), format!("{ended} ended before shutdown"));
            assert!(waited >= least && waited < most, "{ended}: {waited:?}");
        }
    }
    /// The lock is watched while the daemon stops: one lost half a second into a shutdown
    /// leaves `LOST_GRACE` from then, not the rest of the grace. The stop was asked for, so
    /// it is no failure.
    #[tokio::test]
    async fn a_lock_lost_while_stopping_cuts_the_grace_short() {
        let grace = Duration::from_secs(6);
        let after = Duration::from_millis(500);
        let lost = pinakes_core::locks::LOST_GRACE;
        let (stop, _shutdown) = watch::channel(false);
        let mut workers = tokio::task::JoinSet::new();
        workers.spawn(std::future::pending::<()>());
        let started = std::time::Instant::now();
        supervise(
            async {},
            tokio::time::sleep(after),
            Tasks::default(),
            workers,
            stop,
            grace,
        )
        .await
        .unwrap();
        let waited = started.elapsed();
        assert!(
            waited >= after + lost && waited < after + lost + Duration::from_millis(1500),
            "{waited:?}"
        );
    }
    /// `catalogue import` refuses a limit below the stored cards that would remove the others
    /// unless forced (with `--update` too), runs the import otherwise and names the run that ran;
    /// `--request` records a full import asked for and says when no process holds the catalogue.
    #[sqlx::test(migrations = "../../migrations")]
    async fn catalogue_import_guards_its_limit_and_asks_for_imports(pool: sqlx::PgPool) {
        use pinakes_core::catalogue::{store, Card};
        let cards: Vec<Card> = (0..3)
            .map(|n| Card {
                source_id: format!("artist/0000000{n}-0000-4000-8000-000000000000"),
                uri: format!(
                    "https://musicbrainz.org/artist/0000000{n}-0000-4000-8000-000000000000"
                ),
                r#type: "MusicGroup".into(),
                name: format!("Band {n}"),
                ..Card::default()
            })
            .collect();
        store::upsert(&pool, Catalogue::Musicbrainz, 1, &cards, None)
            .await
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let dump = root.join("20261125-001001");
        std::fs::create_dir_all(&dump).unwrap();
        let mut config = Config::default();
        config.catalogues.dir = root.join("catalogues").to_string_lossy().into_owned();
        let import =
            |limit, update, force, from: Option<&std::path::Path>| CatalogueCommand::Import {
                catalogue: Catalogue::Musicbrainz,
                from: from
                    .map(|d| d.to_string_lossy().into_owned())
                    .into_iter()
                    .collect(),
                limit,
                reads: None,
                update,
                request: false,
                force,
                since: None,
            };
        // A limit below the cards would remove the others: refused without --force, also as an
        // update (which hands over to a full import of the new subset). Nothing is read.
        for update in [false, true] {
            let mut out = Vec::new();
            let refused = catalogue_command(
                &pool,
                &config,
                import(Some(1), update, false, Some(&dump)),
                &mut out,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(refused.contains("--force"), "{refused}");
        }
        assert_eq!(
            store::state(&pool, Catalogue::Musicbrainz)
                .await
                .unwrap()
                .unwrap()
                .cards,
            3
        );
        // The official mirror needs the operator's contact.
        let mut out = Vec::new();
        let refused = catalogue_command(&pool, &config, import(None, false, false, None), &mut out)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("http.contact"), "{refused}");
        // --request asks for a full import, and says when no process runs the importer.
        let mut out = Vec::new();
        catalogue_command(
            &pool,
            &config,
            CatalogueCommand::Import {
                catalogue: Catalogue::Musicbrainz,
                from: Vec::new(),
                limit: None,
                reads: None,
                update: false,
                request: true,
                force: false,
                since: None,
            },
            &mut out,
        )
        .await
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("is asked for") && out.contains("no process runs"),
            "{out}"
        );
        assert!(store::state(&pool, Catalogue::Musicbrainz)
            .await
            .unwrap()
            .unwrap()
            .import_requested
            .is_some());
    }

    /// `catalogue import --force` lets the shrink floor remove the rest only for a `--limit` below
    /// the cards held and the scope the cards were read with: a forced full import of a dump that
    /// reads under half the cards fails `shrunk` and removes nothing, also with a `--limit` above
    /// the cards; with a lower `--limit` it goes through.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_forced_import_passes_the_shrink_floor_only_for_a_lower_limit(pool: sqlx::PgPool) {
        use pinakes_core::catalogue::{store, Card};
        use std::io::Write;
        const FIXTURES: &str = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pinakes-core/tests/fixtures/catalogue/musicbrainz"
        );
        // A ustar archive of these files, xz-packed, as the dump's mirror serves it.
        fn tar_xz(files: &[(&str, &[u8])]) -> Vec<u8> {
            let mut out = vec![];
            for (path, data) in files {
                let mut h = [0u8; 512];
                h[..path.len()].copy_from_slice(path.as_bytes());
                h[100..108].copy_from_slice(b"0000644\0");
                h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
                h[156] = b'0';
                h[257..265].copy_from_slice(b"ustar  \0");
                h[148..156].copy_from_slice(b"        ");
                let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
                h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
                out.extend_from_slice(&h);
                out.extend_from_slice(data);
                out.resize(out.len().div_ceil(512) * 512, 0);
            }
            out.resize(out.len() + 1024, 0);
            let mut encoder = liblzma::write::XzEncoder::new(vec![], 3);
            encoder.write_all(&out).unwrap();
            encoder.finish().unwrap()
        }
        let temp = tempfile::tempdir().unwrap();
        let dump = temp.path().join("20261125-001001");
        std::fs::create_dir_all(&dump).unwrap();
        let mut sums = String::new();
        for entity in ["artist", "release-group", "release", "recording"] {
            let body = std::fs::read(format!("{FIXTURES}/{entity}.jsonl")).unwrap();
            let path = format!("mbdump/{entity}");
            let packed = tar_xz(&[
                ("TIMESTAMP", b"2026-11-25 01:17:36.116289+00\n"),
                ("README", b"one entity per line\n"),
                (&path, &body),
            ]);
            let digest: String = <sha2::Sha256 as sha2::Digest>::digest(&packed)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            sums.push_str(&format!("{digest} *{entity}.tar.xz\n"));
            std::fs::write(dump.join(format!("{entity}.tar.xz")), packed).unwrap();
        }
        std::fs::write(dump.join("SHA256SUMS"), sums).unwrap();
        // 40 cards from a finished full import: the fixture's dump holds 17, under half.
        let old: Vec<Card> = (0..40)
            .map(|n| Card {
                source_id: format!("artist/9{n:07}-0000-4000-8000-000000000000"),
                uri: format!("https://musicbrainz.org/artist/9{n:07}-0000-4000-8000-000000000000"),
                r#type: "MusicGroup".into(),
                name: format!("Old band {n}"),
                ..Card::default()
            })
            .collect();
        store::upsert(&pool, Catalogue::Musicbrainz, 1, &old, None)
            .await
            .unwrap();
        sqlx::query("UPDATE catalogue_state SET generation=1,cards=40,last_import_at=now(),run=NULL,phase='idle' WHERE catalogue='musicbrainz'")
            .execute(&pool)
            .await
            .unwrap();
        let olds = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM catalogue_card WHERE name LIKE 'Old band %'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let mut config = Config::default();
        config.catalogues.dir = temp
            .path()
            .join("catalogues")
            .to_string_lossy()
            .into_owned();
        let import = |limit, force| CatalogueCommand::Import {
            catalogue: Catalogue::Musicbrainz,
            from: vec![dump.to_string_lossy().into_owned()],
            limit,
            reads: None,
            update: false,
            request: false,
            force,
            since: None,
        };
        // Forced, the whole catalogue: the floor holds.
        let mut out = Vec::new();
        let failed = catalogue_command(&pool, &config, import(None, true), &mut out)
            .await
            .unwrap_err();
        assert!(
            format!("{failed:#}").ends_with("failed: shrunk"),
            "{failed:#}"
        );
        assert_eq!(olds().await, 40);
        // Forced with a limit above the cards held drops nothing by its limit: the floor holds,
        // also for a limit past what a signed count holds.
        for limit in [100_000_000, u64::MAX] {
            let mut out = Vec::new();
            let failed = catalogue_command(&pool, &config, import(Some(limit), true), &mut out)
                .await
                .unwrap_err();
            assert!(
                format!("{failed:#}").ends_with("failed: shrunk"),
                "{limit}: {failed:#}"
            );
            assert_eq!(olds().await, 40);
        }
        // Forced with a limit below the cards held and the stored scope (none: every card): the
        // rest goes.
        let mut out = Vec::new();
        catalogue_command(&pool, &config, import(Some(20), true), &mut out)
            .await
            .unwrap();
        assert_eq!(olds().await, 0, "{}", String::from_utf8_lossy(&out));
        // The closing line names the run and what it wrote (cards the checks refuse as
        // `rejected`, as the metric counts them); the status table shows the dump read.
        let printed = String::from_utf8(out).unwrap();
        let closing = printed
            .lines()
            .find(|l| l.starts_with("catalogue musicbrainz: import finished"))
            .unwrap_or_else(|| panic!("{printed}"));
        assert!(
            closing.contains(" rejected, ") && closing.contains(" removed"),
            "{closing}"
        );
        assert!(
            printed.lines().any(|l| l.contains("upstream version")),
            "{printed}"
        );
    }

    /// A Wikidata update with a configured limit below the cards stored is refused without
    /// `--force`: past the five-day gap (or with an import already asked for) it hands over to a
    /// full import with that limit, whose end removes the cards past it. The refused command's
    /// `--since` moves nothing.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_wikidata_update_that_may_hand_over_to_a_lower_limit_needs_force(pool: sqlx::PgPool) {
        use pinakes_core::catalogue::store;
        store::ensure_state(&pool, Catalogue::Wikidata)
            .await
            .unwrap();
        sqlx::query("UPDATE catalogue_state SET last_import_at=now(),cards=20,position='{\"time\":\"2026-11-23T00:00:00Z\"}' WHERE catalogue='wikidata'")
            .execute(&pool)
            .await
            .unwrap();
        let mut config = Config::default();
        config.egress.contact = "ops@example.org".into();
        config.catalogues.wikidata.limit = Some(5);
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-15T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut out = Vec::new();
        let err = catalogue_command(
            &pool,
            &config,
            CatalogueCommand::Import {
                catalogue: Catalogue::Wikidata,
                from: Vec::new(),
                limit: None,
                reads: None,
                update: true,
                request: false,
                force: false,
                since: Some(at),
            },
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("--force"), "{err}");
        let state = store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            state.position,
            Some(serde_json::json!({"time": "2026-11-23T00:00:00Z"}))
        );
    }
    /// `update --since`: refused before a first full import, while a full import is under way
    /// and while another process holds the lock (the command's run takes it before the move);
    /// else the position moves to the time and keeps its limit, an update cut off is set aside
    /// and an asked-for import is no longer asked for.
    #[sqlx::test(migrations = "../../migrations")]
    async fn since_moves_the_position_only_when_it_may(pool: sqlx::PgPool) {
        use pinakes_core::catalogue::{run::SessionLock, store};
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-25T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let err = move_position(&pool, Catalogue::Wikidata, at)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no finished full import"), "{err}");
        sqlx::query("UPDATE catalogue_state SET last_import_at=now(),position='{\"time\":\"2026-11-23T00:00:00Z\",\"import\":true,\"limit\":5}',import_requested='a newer dump',run='update',cursor='{\"end\":\"2026-11-26T00:00:00Z\"}' WHERE catalogue='wikidata'")
            .execute(&pool)
            .await
            .unwrap();
        // While another process holds the lock, `catalogue import --update --since` is refused
        // before the position moves (it moves under the run's own lock).
        let held = SessionLock::try_take(&pool, Catalogue::Wikidata.lock_key())
            .await
            .unwrap()
            .unwrap();
        let mut config = Config::default();
        config.egress.contact = "ops@example.org".into();
        let mut out = Vec::new();
        let err = catalogue_command(
            &pool,
            &config,
            CatalogueCommand::Import {
                catalogue: Catalogue::Wikidata,
                from: Vec::new(),
                limit: None,
                reads: None,
                update: true,
                request: false,
                force: false,
                since: Some(at),
            },
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("its lock is held"), "{err}");
        let state = store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.position.unwrap()["time"], "2026-11-23T00:00:00Z");
        held.release().await;
        move_position(&pool, Catalogue::Wikidata, at).await.unwrap();
        let state = store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            state.position,
            Some(serde_json::json!({"time": "2026-11-25T10:00:00Z", "import": false, "limit": 5}))
        );
        assert_eq!(
            (state.run, state.cursor, state.import_requested),
            (None, None, None)
        );
        // While an import the operator asked for (`--request`) waits, --since is refused (that
        // import runs first) and the request stays.
        let requested = pinakes_core::catalogue::run::REQUESTED;
        sqlx::query("UPDATE catalogue_state SET import_requested=$1 WHERE catalogue='wikidata'")
            .bind(requested)
            .execute(&pool)
            .await
            .unwrap();
        let err = move_position(&pool, Catalogue::Wikidata, at)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("--request"), "{err}");
        let state = store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.import_requested.as_deref(), Some(requested));
        sqlx::query("UPDATE catalogue_state SET import_requested=NULL WHERE catalogue='wikidata'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE catalogue_state SET run='import' WHERE catalogue='wikidata'")
            .execute(&pool)
            .await
            .unwrap();
        let err = move_position(&pool, Catalogue::Wikidata, at)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("full import is under way"),
            "{err}"
        );
    }
    /// `catalogue drop` refuses while an importer holds the catalogue's lock; otherwise it
    /// deletes the catalogue's cards, its state row and its directory, and says so. `status`
    /// prints the table.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_drop_command_takes_the_lock_and_removes_the_directory(pool: sqlx::PgPool) {
        use pinakes_core::catalogue::{run::SessionLock, store, Card};
        // A directory of the test's own: `create_dir` refuses one that exists (a name another
        // user made first, or a link), and another name is tried.
        let root = (0u32..)
            .map(|n| {
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                std::env::temp_dir().join(format!(
                    "pinakesd-drop-test-{}-{at}-{n}",
                    std::process::id()
                ))
            })
            .find(|dir| match std::fs::create_dir(dir) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(error) => panic!("{}: {error}", dir.display()),
            })
            .unwrap();
        let mut config = Config::default();
        config.catalogues.dir = root.to_string_lossy().into_owned();
        config.catalogues.wikidata.enabled = false;
        let card = Card {
            source_id: "Q1".into(),
            uri: "https://en.wikipedia.org/wiki/One".into(),
            r#type: "Thing".into(),
            name: "One".into(),
            ..Card::default()
        };
        store::upsert(&pool, Catalogue::Wikidata, 1, &[card], None)
            .await
            .unwrap();
        let dir = config.catalogues.work_dir(Catalogue::Wikidata);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dump.part"), b"x").unwrap();
        let drop = CatalogueCommand::Drop(Catalogue::Wikidata);
        // An importer holds the lock: refused, nothing deleted.
        let importer = SessionLock::try_take(&pool, Catalogue::Wikidata.lock_key())
            .await
            .unwrap()
            .unwrap();
        let mut out = Vec::new();
        let refused = catalogue_command(&pool, &config, drop.clone(), &mut out)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("is running"), "{refused}");
        assert!(dir.join("dump.part").exists());
        assert!(store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .is_some());
        importer.release().await;
        // Free: the cards, the state row and the directory go, and the output says so.
        let mut out = Vec::new();
        catalogue_command(&pool, &config, drop.clone(), &mut out)
            .await
            .unwrap();
        let printed = String::from_utf8(out).unwrap();
        let absolute = std::path::absolute(&dir).unwrap();
        assert!(
            printed.contains("dropped 1 cards of catalogue wikidata"),
            "{printed}"
        );
        assert!(
            printed.contains(&format!("removed {}", absolute.display())),
            "{printed}"
        );
        assert!(!dir.exists());
        assert!(store::state(&pool, Catalogue::Wikidata)
            .await
            .unwrap()
            .is_none());
        // Again: nothing left, and no directory to remove.
        let mut out = Vec::new();
        catalogue_command(&pool, &config, drop.clone(), &mut out)
            .await
            .unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("dropped 0 cards"), "{printed}");
        assert!(printed.contains("no directory"), "{printed}");
        let mut out = Vec::new();
        catalogue_command(&pool, &config, CatalogueCommand::Status, &mut out)
            .await
            .unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert_eq!(printed.lines().count(), 10);
        let wikidata: Vec<_> = printed.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(wikidata[..2], ["wikidata", "no"]);
        let _ = std::fs::remove_dir_all(&root);
    }
    /// A catalogue's directory that is a link (to a directory elsewhere) is removed as the link:
    /// the drop never follows it, nor a link inside the directory, and what they point to stays.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_drop_removes_a_linked_directory_without_following_it(pool: sqlx::PgPool) {
        // A directory of the test's own (`create_dir` refuses a name that exists).
        let root = (0u32..)
            .map(|n| {
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                std::env::temp_dir().join(format!(
                    "pinakesd-drop-link-test-{}-{at}-{n}",
                    std::process::id()
                ))
            })
            .find(|dir| match std::fs::create_dir(dir) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(error) => panic!("{}: {error}", dir.display()),
            })
            .unwrap();
        let catalogues = root.join("catalogues");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&catalogues).unwrap();
        std::fs::create_dir_all(elsewhere.join("inner")).unwrap();
        std::fs::write(elsewhere.join("keep.txt"), b"kept").unwrap();
        std::fs::write(elsewhere.join("inner/keep.txt"), b"kept").unwrap();
        let mut config = Config::default();
        config.catalogues.dir = catalogues.to_string_lossy().into_owned();
        config.catalogues.wikidata.enabled = false;
        config.catalogues.software.enabled = false;
        let drop = |catalogue| CatalogueCommand::Drop(catalogue);
        // Wikidata's directory is a link to `elsewhere`.
        let linked = config.catalogues.work_dir(Catalogue::Wikidata);
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        let mut out = Vec::new();
        catalogue_command(&pool, &config, drop(Catalogue::Wikidata), &mut out)
            .await
            .unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("removed "), "{printed}");
        assert!(
            std::fs::symlink_metadata(&linked).is_err(),
            "the link stays"
        );
        assert_eq!(std::fs::read(elsewhere.join("keep.txt")).unwrap(), b"kept");
        assert_eq!(
            std::fs::read(elsewhere.join("inner/keep.txt")).unwrap(),
            b"kept"
        );
        // The software directory holds a link to `elsewhere`: the directory goes, the link with
        // it, and what it points to stays.
        let dir = config.catalogues.work_dir(Catalogue::Software);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.part"), b"x").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("link")).unwrap();
        let mut out = Vec::new();
        catalogue_command(&pool, &config, drop(Catalogue::Software), &mut out)
            .await
            .unwrap();
        assert!(!dir.exists());
        assert_eq!(std::fs::read(elsewhere.join("keep.txt")).unwrap(), b"kept");
        assert_eq!(
            std::fs::read(elsewhere.join("inner/keep.txt")).unwrap(),
            b"kept"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    /// A drop whose lock's session ends while it deletes (a database restart) stops: it deletes
    /// nothing more, keeps the state row and says the lock was lost, so it never deletes beside an
    /// importer that took the lock meanwhile.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_drop_that_loses_its_lock_stops(pool: sqlx::PgPool) {
        use pinakes_core::catalogue::{store, Card};
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.catalogues.dir = temp.path().to_string_lossy().into_owned();
        config.catalogues.wikidata.enabled = false;
        let card = Card {
            source_id: "Q1".into(),
            uri: "https://en.wikipedia.org/wiki/One".into(),
            r#type: "Thing".into(),
            name: "One".into(),
            ..Card::default()
        };
        store::upsert(&pool, Catalogue::Wikidata, 1, &[card], None)
            .await
            .unwrap();
        // Another transaction holds the cards: the drop's first delete waits for it.
        let mut blocker = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE catalogue_card IN SHARE MODE")
            .execute(&mut *blocker)
            .await
            .unwrap();
        let holder = || async {
            sqlx::query_scalar::<_, i32>("SELECT pid FROM pg_locks WHERE locktype='advisory' AND granted AND objid=($1::bigint)::oid AND database=(SELECT oid FROM pg_database WHERE datname=current_database())")
                .bind(Catalogue::Wikidata.lock_key())
                .fetch_optional(&pool)
                .await
                .unwrap()
        };
        // Once the drop waits for the blocker, end its lock's session.
        let end_session = async {
            let started = std::time::Instant::now();
            let pid = loop {
                let waits: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE '%DELETE FROM catalogue_card c%')")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                if let (true, Some(pid)) = (waits, holder().await) {
                    break pid;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(60),
                    "the drop never waited"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            sqlx::query("SELECT pg_terminate_backend($1, 5000)")
                .bind(pid)
                .execute(&pool)
                .await
                .unwrap();
        };
        let mut out = Vec::new();
        let dropping = catalogue_command(
            &pool,
            &config,
            CatalogueCommand::Drop(Catalogue::Wikidata),
            &mut out,
        );
        // Two lock checks at most (`locks::LOCK_CHECK`), while the delete still waits.
        let (dropped, ()) = tokio::time::timeout(Duration::from_secs(90), async {
            tokio::join!(dropping, end_session)
        })
        .await
        .expect("the drop stops once its lock is lost");
        let err = dropped.unwrap_err().to_string();
        assert!(err.contains("lock") && err.contains("lost"), "{err}");
        blocker.rollback().await.unwrap();
        assert_eq!(
            store::state(&pool, Catalogue::Wikidata)
                .await
                .unwrap()
                .map(|s| s.cards),
            Some(1)
        );
    }
    /// The drop removes the catalogue's directory only while its lock is still held: once the
    /// lock's session has ended, the directory stays and the drop says the lock was lost.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_drop_removes_the_directory_only_while_it_holds_the_lock(pool: sqlx::PgPool) {
        use pinakes_core::catalogue::run::{CatalogueLockLost, SessionLock};
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.catalogues.dir = temp.path().to_string_lossy().into_owned();
        let dir = config.catalogues.work_dir(Catalogue::Wikidata);
        std::fs::create_dir_all(&dir).unwrap();
        let mut lock = SessionLock::try_take(&pool, Catalogue::Wikidata.lock_key())
            .await
            .unwrap()
            .unwrap();
        sqlx::query("SELECT pg_terminate_backend(pid, 5000) FROM pg_locks WHERE locktype='advisory' AND granted AND objid=($1::bigint)::oid AND database=(SELECT oid FROM pg_database WHERE datname=current_database())")
            .bind(Catalogue::Wikidata.lock_key())
            .execute(&pool)
            .await
            .unwrap();
        let mut out = Vec::new();
        let err = remove_work_dir(&mut lock, &config, Catalogue::Wikidata, &mut out)
            .await
            .unwrap_err();
        assert!(err.is::<CatalogueLockLost>(), "{err}");
        assert!(dir.exists());
        // Held, it goes.
        let mut lock = SessionLock::try_take(&pool, Catalogue::Wikidata.lock_key())
            .await
            .unwrap()
            .unwrap();
        let mut out = Vec::new();
        remove_work_dir(&mut lock, &config, Catalogue::Wikidata, &mut out)
            .await
            .unwrap();
        assert!(!dir.exists());
        lock.release().await;
    }
    /// A drop refuses a catalogue its configuration has on, and says how to switch it off.
    #[test]
    fn a_drop_refuses_a_catalogue_that_is_on() {
        let mut config = Config::default();
        let refused = refuse_enabled_drop(&config, Catalogue::Osm)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("[catalogues.osm] enabled = false"),
            "{refused}"
        );
        config.catalogues.osm.enabled = false;
        refuse_enabled_drop(&config, Catalogue::Osm).unwrap();
        assert!(refuse_enabled_drop(&config, Catalogue::Wikidata).is_err());
        config.catalogues.enabled = false;
        refuse_enabled_drop(&config, Catalogue::Wikidata).unwrap();
    }
    #[test]
    fn warns_when_the_admin_listener_has_no_token() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(output.clone());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            warn_admin_without_token("127.0.0.1:9090".parse().unwrap(), true);
            assert!(output.lock().unwrap().is_empty());
            warn_admin_without_token("127.0.0.1:9090".parse().unwrap(), false);
        });
        let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert_eq!(logs.matches("admin listener has no admin_token").count(), 1);
        assert!(logs.contains("127.0.0.1:9090"));
        assert!(logs.contains("PINAKES__ADMIN_TOKEN"));
    }
    #[test]
    fn warns_for_non_loopback_admin_binds_only() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(output.clone());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for local in ["127.0.0.1:9090", "[::1]:9090"] {
                warn_admin_listener(local.parse().unwrap());
            }
            assert!(output.lock().unwrap().is_empty());
            for exposed in ["0.0.0.0:9090", "[::]:9090", "192.168.1.1:9090"] {
                warn_admin_listener(exposed.parse().unwrap());
            }
        });
        let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert_eq!(logs.matches("bearer authentication is required").count(), 3);
        assert!(logs.contains("0.0.0.0:9090"));
        assert!(logs.contains("[::]:9090"));
    }
}
