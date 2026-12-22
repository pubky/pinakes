//! How many cards of each type every catalogue stores, for a search's `facet=type`. A catalogue
//! holds up to a hundred million cards, so no request counts them: one background task of the
//! daemon ([`run`]) does, one catalogue at a time, and a search reads the last finished counts
//! ([`TypeCounts::finished`]).
//!
//! A catalogue is counted when the daemon starts, when a run the last count met under way has
//! ended, and else, while its cards change, once every [`RECOUNT_EVERY`]: so its counts follow
//! an import at most that much later, plus the count itself. One whose count takes long waits
//! [`PAUSE_PER_COUNT`] times as long, so that counting never reads all the time. A count that
//! fails keeps the one before it and is tried again after [`RECOUNT_EVERY`].
use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::{Connection, PgPool};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

/// The least time between two counts of a catalogue whose cards change, and from a failed count
/// to the next try.
pub const RECOUNT_EVERY: Duration = Duration::from_secs(15 * 60);
/// How many times as long as its last count took a catalogue waits for the next, when that is
/// more than [`RECOUNT_EVERY`]: a count reads a big catalogue's whole table while an import keeps
/// its index from answering alone.
const PAUSE_PER_COUNT: u32 = 10;
/// How often [`run`] asks which catalogues are due.
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// The longest one catalogue's count may take; Postgres stops it there.
const COUNT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// The pass's name among the background loops (`telemetry::BACKGROUND_LOOPS`).
const PASS: &str = "catalogue_counts";

/// A catalogue's stored cards by type.
pub type Counts = Arc<Vec<(String, i64)>>;

/// The last finished counts of each catalogue, shared by the daemon's task and the API.
#[derive(Default)]
pub struct TypeCounts(Mutex<HashMap<String, Entry>>);

/// What is known of one catalogue's counts.
struct Entry {
    /// The last finished counts; none until a count has finished.
    counts: Option<Counts>,
    /// The state row's `updated_at` that count began at, and whether a run was under way.
    mark: Mark,
    /// When the last count ended, finished or failed.
    tried: Instant,
    /// How long after `tried` the next may begin.
    pause: Duration,
    failed: bool,
}

/// How long a catalogue waits after a count that finished in `took`.
fn pause(took: Duration) -> Duration {
    RECOUNT_EVERY.max(took * PAUSE_PER_COUNT)
}

/// A catalogue's state row as a count sees it: every write of its cards moves `updated_at`. A
/// catalogue with no row (it never ran) is as at the epoch.
#[derive(Clone, Copy, Debug, PartialEq, sqlx::FromRow)]
struct Mark {
    updated_at: DateTime<Utc>,
    running: bool,
}
impl Mark {
    async fn read(pool: &PgPool, catalogue: &str) -> Result<Self> {
        Ok(sqlx::query_as("SELECT coalesce(max(updated_at),'epoch') AS updated_at,coalesce(bool_or(run IS NOT NULL),false) AS running FROM catalogue_state WHERE catalogue=$1")
            .bind(catalogue)
            .fetch_one(pool)
            .await?)
    }
}

impl Entry {
    /// Whether the catalogue, now at `mark`, is due for a count.
    fn due(&self, mark: Mark) -> bool {
        (self.failed || self.mark.updated_at != mark.updated_at)
            && (self.tried.elapsed() >= self.pause
                || (!self.failed && self.mark.running && !mark.running))
    }
}

impl TypeCounts {
    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// The last finished counts of each of `catalogues`, in their order; `None` while one of them
    /// has none yet.
    pub fn finished(&self, catalogues: &[String]) -> Option<Vec<Counts>> {
        let entries = self.entries();
        catalogues
            .iter()
            .map(|c| entries.get(c).and_then(|e| e.counts.clone()))
            .collect()
    }
    /// Counts each of `catalogues` that is due, one after another. Whether every one of them has
    /// finished counts and none failed last; the last error when a count failed.
    async fn pass(&self, pool: &PgPool, catalogues: &[String]) -> Result<bool> {
        let mut failure = None;
        for catalogue in catalogues {
            if let Err(error) = self.follow(pool, catalogue).await {
                tracing::warn!(
                    catalogue,
                    kind = crate::resolver::error_class(&error),
                    "counting a catalogue's cards by type failed: its last counts stay, and it is tried again"
                );
                failure = Some(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => {
                let entries = self.entries();
                Ok(catalogues
                    .iter()
                    .all(|c| entries.get(c).is_some_and(|e| !e.failed)))
            }
        }
    }
    /// Counts `catalogue` when it is due.
    async fn follow(&self, pool: &PgPool, catalogue: &str) -> Result<()> {
        // Read before the count: a write during it makes the catalogue due again.
        let mark = Mark::read(pool, catalogue).await?;
        let due = self.entries().get(catalogue).is_none_or(|e| e.due(mark));
        if due {
            self.recount(pool, catalogue, mark, COUNT_TIMEOUT).await?;
        }
        Ok(())
    }
    /// Counts `catalogue`, at `mark`, and keeps the result; the counts before it when it fails.
    async fn recount(
        &self,
        pool: &PgPool,
        catalogue: &str,
        mark: Mark,
        timeout: Duration,
    ) -> Result<()> {
        let began = Instant::now();
        let counted = count(pool, catalogue, timeout).await;
        let pause = match &counted {
            Ok(_) => pause(began.elapsed()),
            Err(_) => RECOUNT_EVERY,
        };
        let mut entries = self.entries();
        let before = entries.remove(catalogue).and_then(|e| e.counts);
        let (counts, result) = match counted {
            Ok(counts) => (Some(Arc::new(counts)), Ok(())),
            Err(error) => (before, Err(error)),
        };
        entries.insert(
            catalogue.to_owned(),
            Entry {
                counts,
                mark,
                tried: Instant::now(),
                pause,
                failed: result.is_err(),
            },
        );
        result
    }
    /// Tests: counts each of `catalogues` now, due or not, each within `timeout` (the daemon's
    /// without one).
    #[doc(hidden)]
    #[cfg(any(test, feature = "test-util"))]
    pub async fn refresh(
        &self,
        pool: &PgPool,
        catalogues: &[String],
        timeout: Option<Duration>,
    ) -> Result<()> {
        for catalogue in catalogues {
            let mark = Mark::read(pool, catalogue).await?;
            self.recount(pool, catalogue, mark, timeout.unwrap_or(COUNT_TIMEOUT))
                .await?;
        }
        Ok(())
    }
}

/// The stored cards of `catalogue` by type, read from the `(catalogue, type, fame, id)` index in
/// one statement of at most `timeout`, on a connection taken out of `pool` for it: dropped (the
/// daemon stops), it closes, and Postgres stops the count within seconds.
async fn count(pool: &PgPool, catalogue: &str, timeout: Duration) -> Result<Vec<(String, i64)>> {
    let mut connection = pool.acquire().await?.detach();
    sqlx::query("SELECT set_config('statement_timeout',$1,false),set_config('client_connection_check_interval','5s',false),set_config('max_parallel_workers_per_gather','0',false)")
        .bind(format!("{}ms", timeout.as_millis().max(1)))
        .execute(&mut connection)
        .await?;
    let counts = sqlx::query_as(
        "SELECT type,count(*) FROM catalogue_card WHERE catalogue=$1 GROUP BY type ORDER BY type",
    )
    .bind(catalogue)
    .fetch_all(&mut connection)
    .await?;
    let _ = connection.close().await;
    Ok(counts)
}

/// Keeps `counts` of `catalogues` (those that are on) until shutdown.
pub async fn run(
    counts: Arc<TypeCounts>,
    pool: PgPool,
    catalogues: Vec<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    if catalogues.is_empty() {
        let _ = shutdown.changed().await;
        return;
    }
    loop {
        let pass = tokio::select! {
            _ = shutdown.changed() => break,
            pass = counts.pass(&pool, &catalogues) => pass,
        };
        // While a failed count waits for its next try, no pass counts as one without an error.
        if !matches!(pass, Ok(false)) {
            crate::telemetry::background_pass(PASS, &pass);
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(CHECK_EVERY) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
    }
    fn mark(secs: i64, running: bool) -> Mark {
        Mark {
            updated_at: at(secs),
            running,
        }
    }
    fn entry(mark: Mark, failed: bool) -> Entry {
        Entry {
            counts: None,
            mark,
            tried: Instant::now(),
            pause: RECOUNT_EVERY,
            failed,
        }
    }

    /// A catalogue whose cards change is counted at most once every 15 minutes, and at once when
    /// the run its last count met has ended; one whose cards did not change, never again.
    #[tokio::test(start_paused = true)]
    async fn a_changed_catalogue_is_due_every_15_minutes_or_when_its_run_ends() {
        let (idle, importing) = (entry(mark(0, false), false), entry(mark(0, true), false));
        assert!(!idle.due(mark(5, false)));
        assert!(!idle.due(mark(5, true)));
        assert!(!importing.due(mark(5, true)));
        assert!(importing.due(mark(5, false)));
        tokio::time::advance(RECOUNT_EVERY - Duration::from_secs(1)).await;
        assert!(!idle.due(mark(5, false)));
        assert!(!importing.due(mark(5, true)));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(idle.due(mark(5, false)));
        assert!(importing.due(mark(5, true)));
        assert!(!idle.due(mark(0, false)));
    }
    /// A count of up to a minute and a half waits the 15 minutes, a longer one ten times itself.
    #[test]
    fn a_long_count_waits_longer() {
        let secs = Duration::from_secs;
        assert_eq!(pause(secs(1)), RECOUNT_EVERY);
        assert_eq!(pause(secs(90)), RECOUNT_EVERY);
        assert_eq!(pause(secs(300)), secs(3000));
    }
    /// A failed count is tried again after 15 minutes, whether or not the cards changed.
    #[tokio::test(start_paused = true)]
    async fn a_failed_count_waits_for_its_next_try() {
        let failed = entry(mark(0, true), true);
        assert!(!failed.due(mark(0, true)));
        assert!(!failed.due(mark(5, false)));
        tokio::time::advance(RECOUNT_EVERY).await;
        assert!(failed.due(mark(0, true)));
        assert!(failed.due(mark(5, false)));
    }
}
