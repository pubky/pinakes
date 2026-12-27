//! Pinakes indexes resource facts; Nexus remains the social source of truth.
pub mod adapter;
pub(crate) mod agents;
pub mod alias;
pub mod also_on;
pub mod api;
pub(crate) mod app_ids;
pub mod barcode;
pub mod canary;
pub mod capability;
pub mod catalogue;
pub mod change_api;
pub mod changes;
pub(crate) mod collections;
pub mod config;
pub mod embed;
pub mod episodes;
pub mod event;
pub(crate) mod forms;
pub mod group_keys;
pub mod groups;
pub(crate) mod hints;
pub mod hubs;
pub(crate) mod identity;
pub mod ingest;
pub mod kinds;
pub mod lei;
pub mod links;
pub mod locks;
pub mod lookups;
pub mod maintenance;
pub(crate) mod matching;
pub mod model;
pub mod music;
pub mod music_enrichment;
mod music_identity;
pub mod music_sources;
pub mod nexus;
pub mod osm_dump;
pub mod podcast_index_api;
pub mod post;
pub mod queue;
pub mod recipes;
pub mod resolver;
pub mod same_event;
pub mod same_recording;
pub mod scheduler;
pub mod search_index;
pub mod source;
pub mod sources;
pub(crate) mod spatial;
pub mod store;
pub mod suppression;
pub mod telemetry;
#[cfg(any(test, feature = "test-util"))]
pub mod test_support;
pub mod wikimedia;
pub(crate) mod wikipedia;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// The process-wide source settings, read once at startup before any resolver or source runs: the
/// official sources' switches, and what each source takes from the configuration (its tokens;
/// `sources::configure`). Every process that resolves links calls it: the daemon and the e2e
/// driver.
pub fn configure_sources(config: &config::Config) {
    sources::configure(config);
}

/// Bring the database to this build's schema: every file of `migrations/` it does not have yet, in
/// order, each in one transaction, so a file that fails or is cut off changes nothing and the next
/// start tries it again. A database that has them all is left as it is.
///
/// A database that holds data is upgraded only while no other daemon runs on it: this takes the
/// instance lock for as long as it runs. One whose files are not this build's (a changed file, or
/// one a later version added) is refused, with where the way on is described; nothing is altered.
pub async fn migrate(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let (from, pending) = pending(pool).await?;
    // Held until this returns: an older daemon still on this database would go on writing under a
    // schema it does not know.
    let alone = match from {
        Some(from) if !pending.is_empty() => {
            tracing::info!(from, to = ?pending, "upgrading the database schema");
            Some(alone(pool).await?)
        }
        _ => None,
    };
    let started = std::time::Instant::now();
    let applied = apply(pool).await;
    if let Some(alone) = alone {
        // The migration's own error first: a lost connection may be behind both.
        let released = alone.release().await;
        applied?;
        released?;
        tracing::info!(
            to = pending.last(),
            ms = started.elapsed().as_millis() as u64,
            "the database schema is upgraded"
        );
        return Ok(());
    }
    applied
}
async fn apply(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    use sqlx::migrate::MigrateError;
    let mut connection = pool.acquire().await?;
    let ran = MIGRATOR.run(&mut *connection).await;
    if ran.is_err() {
        // sqlx leaves its own advisory lock on the connection when it fails: back in the pool, it
        // would keep the next try waiting forever.
        let _ = connection.close().await;
    }
    match ran {
        Ok(()) => Ok(()),
        Err(MigrateError::VersionMismatch(version)) => anyhow::bail!(
            "this database was built from another version of migration {version} and is left as it \
             is; docs/operations.md (Database) says what to do"
        ),
        Err(MigrateError::VersionMissing(version)) => anyhow::bail!(
            "this database has migration {version}, which this version of Pinakes does not know: a \
             later one upgraded it, and it is left as it is. Run that version, or go back to a \
             backup from before the upgrade: docs/operations.md (Database)"
        ),
        Err(MigrateError::ExecuteMigration(error, version)) => Err(anyhow::Error::new(error)
            .context(format!(
                "migration {version} failed and was rolled back whole: the database is as it was \
                 before it, and the next start tries again; docs/operations.md (Database)"
            ))),
        Err(error) => Err(error.into()),
    }
}
/// The last migration the database has (none on a database without the schema) and those of this
/// build it does not have yet.
async fn pending(pool: &sqlx::PgPool) -> anyhow::Result<(Option<i64>, Vec<i64>)> {
    let known: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(pool)
        .await?;
    let applied: Vec<i64> = if known {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await?
    } else {
        vec![]
    };
    let pending = MIGRATOR
        .iter()
        .map(|m| m.version)
        .filter(|v| !applied.contains(v))
        .collect();
    Ok((applied.last().copied(), pending))
}
/// The instance lock, for a schema upgrade: a daemon that is just stopping gets ten seconds to give
/// it up.
async fn alone(pool: &sqlx::PgPool) -> anyhow::Result<locks::InstanceLock> {
    use anyhow::Context as _;
    let mut tries = 0;
    loop {
        match locks::own_database(pool).await {
            Err(_) if tries < 20 => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            taken => return taken.context(
                "the database schema is upgraded only while no other pinakesd runs on it: stop \
                     that one first",
            ),
        }
    }
}
