//! What the hint passes (same_event, same_recording) share: their job loop, their queues'
//! claims, how a change to the pairs is committed, and how a pass picks candidates with room.
use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use std::{future::Future, time::Duration};
use tokio::sync::watch;

/// How often a hint's loop sweeps.
const SWEEP_EVERY: Duration = Duration::from_secs(3600);
/// How long a hint's loop waits after a pass that found no work, or failed.
const IDLE: Duration = Duration::from_secs(5);

/// What a hint's job loop ([`run`]) takes from its hint.
pub struct Job<S, D> {
    /// The pass's name among the background loops (`telemetry::BACKGROUND_LOOPS`).
    pub pass: &'static str,
    /// The sweep's name there.
    pub sweep_pass: &'static str,
    /// The sweep: marks the resources the triggers did not; the resources marked.
    pub sweep: S,
    /// One pass over the hint's queue; the resources claimed.
    pub drain: D,
    /// Logs, from the hint's own module, that a failed `sweep` or `pass` (the step) is tried
    /// again.
    pub will_retry: fn(step: &'static str, error: &anyhow::Error),
}

/// A hint's job loop, until shutdown: the sweep once an hour (a failed one again on the next
/// turn), then a pass; after a pass that claimed something the next one at once, since more may
/// be due, and after one that found nothing or failed in five seconds. Each sweep and pass is
/// counted as a pass of its background loop (`telemetry::background_pass`).
pub async fn run<S, SF, D, DF>(job: Job<S, D>, mut shutdown: watch::Receiver<bool>)
where
    S: Fn() -> SF,
    SF: Future<Output = Result<u64>>,
    D: Fn() -> DF,
    DF: Future<Output = Result<usize>>,
{
    let mut swept: Option<tokio::time::Instant> = None;
    loop {
        if swept.is_none_or(|at| at.elapsed() >= SWEEP_EVERY) {
            let result = (job.sweep)().await;
            crate::telemetry::background_pass(job.sweep_pass, &result);
            match result {
                Ok(_) => swept = Some(tokio::time::Instant::now()),
                Err(error) => (job.will_retry)("sweep", &error),
            }
        }
        let pass = tokio::select! { _=shutdown.changed()=>break, result=(job.drain)()=>result };
        crate::telemetry::background_pass(job.pass, &pass);
        match pass {
            // There was work: more may be due, so go on at once.
            Ok(n) if n > 0 => {
                tokio::task::yield_now().await;
                continue;
            }
            Ok(_) => {}
            Err(error) => (job.will_retry)("pass", &error),
        }
        tokio::select! { _=shutdown.changed()=>break, _=tokio::time::sleep(IDLE)=>{} }
    }
}

/// Candidates a read examines at most, in both hints: those passed over for having no room
/// (`has_room`) count, so a read in a crowd of one recording's or one event's pages is bounded
/// however dense the crowd. A read that runs out with room left stores the position it stopped
/// at and is read again from there.
pub const SCAN: i64 = 100;

/// Takes a hint's write lock (`locks::SAME_RECORDING` or `locks::SAME_EVENT`) for `tx`, before
/// its first write to the hint's units, pairs, refill marks or queue: the hint's pass, its sweep
/// and the orphan cleanup's part never write those rows at once, so no lock cycle can form
/// between them, whatever order each takes rows in. A save stays outside it: it only marks the
/// queue from its triggers, under a row lock (`FOR NO KEY UPDATE`) none of these waits for.
pub async fn lock(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, key: i64) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Whether `error` is PostgreSQL's deadlock (`40P01`), whose victim's transaction rolled back.
pub fn deadlocked(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<sqlx::Error>()
            .and_then(|e| e.as_database_error())
            .is_some_and(|d| d.code().as_deref() == Some("40P01"))
    })
}

/// Runs `step` (one transaction), and once more when it ended in a deadlock (a cycle the hint
/// locks do not cover, such as one with a save's trigger), logging the retry; a second deadlock
/// is returned, for the caller to leave the work for the next run.
pub async fn once_more_if_deadlocked<T, F, Fut>(what: &str, step: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    match step().await {
        Err(error) if deadlocked(&error) => {
            tracing::warn!(step = what, error = %crate::resolver::log_error(&error), "deadlock: retried once");
            step().await
        }
        result => result,
    }
}

/// Commits a change to the pairs with the search revision moved in the same transaction: a
/// search page reads the revision and the pairs in one snapshot (`api::REVISION`), so a page that
/// has not seen the pairs is never answered 304 (`store::note_search_write`).
pub async fn commit_changed(mut tx: sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    crate::store::note_search_write(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

/// SQL: whether `candidate` has room among the units that name it (the pairs in `table`, whose
/// naming column is `owner`) for a pair from `me` scoring `score`: fewer than `cap` of them rank
/// above it in the order the incoming cap keeps, the score, then the namer's id. A candidate
/// without room is never named, so the cap pushes out only a pair that a better one displaces,
/// and a crowd settles instead of trimming and refilling the same pairs over and over.
pub fn has_room(
    table: &str,
    owner: &str,
    candidate: &str,
    me: &str,
    score: &str,
    cap: &str,
) -> String {
    format!("(SELECT count(*) FROM {table} p WHERE p.other_id={candidate} AND (p.score>{score} OR (p.score={score} AND p.{owner}<{me})))<{cap}")
}

// A hint's queue is its `table` (`same_event_dirty`, `same_recording_dirty`): one row per due
// resource. A claim is settled only while it is still valid: the entry holds it and it has not
// run out. A change saved after it ran out leaves the entry's time as it was (the trigger only
// moves it earlier), so an expired claim is left due and the resource is read again.

/// Claims up to `n` due resources of `table` (never one a save is still marking: its row is
/// locked) for `lease`: each one's entry stays, moved `lease` ahead, and the time it was moved to
/// is the claim.
pub async fn claim(
    pool: &PgPool,
    table: &str,
    n: i64,
    lease: Duration,
) -> Result<Vec<(String, DateTime<Utc>)>> {
    let rows = sqlx::query(&format!("UPDATE {table} d SET next_attempt_at=now()+$2*interval '1 millisecond' \
        WHERE d.resource_id IN (SELECT resource_id FROM {table} WHERE next_attempt_at<=now() ORDER BY next_attempt_at,resource_id LIMIT $1 FOR UPDATE SKIP LOCKED) \
        RETURNING d.resource_id,d.next_attempt_at"))
        .bind(n)
        .bind(lease.as_millis() as f64)
        .fetch_all(pool)
        .await?;
    rows.iter()
        .map(|r| Ok((r.try_get("resource_id")?, r.try_get("next_attempt_at")?)))
        .collect()
}

/// A claimed resource read in full: its entry in `table` goes, if the claim is still valid.
pub async fn settle(pool: &PgPool, table: &str, id: &str, claimed: &DateTime<Utc>) -> Result<()> {
    sqlx::query(&format!(
        "DELETE FROM {table} WHERE resource_id=$1 AND next_attempt_at=$2 AND next_attempt_at>now()"
    ))
    .bind(id)
    .bind(claimed)
    .execute(pool)
    .await?;
    Ok(())
}

/// A claimed resource due again `after_secs` from now, if the claim is still valid.
pub async fn release(
    pool: &PgPool,
    table: &str,
    id: &str,
    claimed: &DateTime<Utc>,
    after_secs: i64,
) -> Result<()> {
    sqlx::query(&format!("UPDATE {table} SET next_attempt_at=now()+$3*interval '1 second' WHERE resource_id=$1 AND next_attempt_at=$2 AND next_attempt_at>now()"))
        .bind(id)
        .bind(claimed)
        .bind(after_secs)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    };

    /// A real deadlock (`40P01`) of two connections that each hold an advisory lock and wait for
    /// the other's, as the error of a step: the one whose check finds the cycle (a second after
    /// its wait began) gets it; the other looks only after a minute.
    async fn deadlock(pool: &PgPool) -> anyhow::Error {
        let patient = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(
                (*pool.connect_options())
                    .clone()
                    .options([("deadlock_timeout", "60s")]),
            )
            .await
            .unwrap();
        let mut first = patient.begin().await.unwrap();
        let mut second = pool.begin().await.unwrap();
        for (tx, key) in [(&mut first, 1), (&mut second, 2)] {
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(key as i64)
                .execute(&mut **tx)
                .await
                .unwrap();
        }
        let waiting = tokio::spawn(async move {
            sqlx::query("SELECT pg_advisory_xact_lock(2)")
                .execute(&mut *first)
                .await
                .map(|_| first)
        });
        tokio::time::timeout(Duration::from_secs(20), async {
            while sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock'")
                .fetch_one(pool)
                .await
                .unwrap()
                == 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first connection waits");
        let error = sqlx::query("SELECT pg_advisory_xact_lock(1)")
            .execute(&mut *second)
            .await
            .unwrap_err();
        drop(second);
        waiting.await.unwrap().unwrap().rollback().await.unwrap();
        anyhow::Error::new(error).context("a step")
    }

    /// A step that ends in a deadlock runs once more: the second run's answer stands, and a
    /// second deadlock is returned after two runs, for the caller to leave the work for the next
    /// run. Any other failure is returned after one run.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_deadlocked_step_runs_once_more_and_a_second_is_returned(pool: PgPool) {
        let error = deadlock(&pool).await;
        assert!(deadlocked(&error), "{error:#}");
        assert!(!deadlocked(&anyhow::anyhow!("another failure")));
        let (pool, runs) = (&pool, &AtomicUsize::new(0));
        let once = once_more_if_deadlocked("a step", move || async move {
            match runs.fetch_add(1, Ordering::SeqCst) {
                0 => Err(deadlock(pool).await),
                n => Ok(n),
            }
        })
        .await;
        assert_eq!((once.unwrap(), runs.load(Ordering::SeqCst)), (1, 2));
        let runs = &AtomicUsize::new(0);
        let twice = once_more_if_deadlocked("a step", move || async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(deadlock(pool).await)
        })
        .await
        .unwrap_err();
        assert!(deadlocked(&twice), "{twice:#}");
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        let runs = &AtomicUsize::new(0);
        let other = once_more_if_deadlocked("a step", move || async move {
            runs.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(anyhow::anyhow!("another failure"))
        })
        .await;
        assert!(other.is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// The loop both hints run. A failed sweep is tried again on the next turn and then not
    /// for an hour; a pass that claimed something is followed by the next at once, one that
    /// found nothing or failed by one five seconds later; each failure is logged by the hint
    /// (as a `sweep` or a `pass`) and counted for its own background loop; a shutdown ends the
    /// loop.
    #[tokio::test(start_paused = true)]
    async fn the_job_loop_sweeps_hourly_and_passes_while_there_is_work() {
        static RETRIED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
        let started = tokio::time::Instant::now();
        let (sweeps, passes) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (swept_at, passed_at) = (Mutex::new(vec![]), Mutex::new(vec![]));
        let failures = || {
            ["same_recording_sweep", "same_recording"].map(crate::telemetry::background_failures)
        };
        let before = failures();
        let (stop, shutdown) = watch::channel(false);
        let job = Job {
            pass: "same_recording",
            sweep_pass: "same_recording_sweep",
            sweep: || {
                let n = sweeps.fetch_add(1, Ordering::SeqCst);
                swept_at.lock().unwrap().push(started.elapsed().as_secs());
                async move {
                    anyhow::ensure!(n > 0, "the first sweep fails");
                    Ok(0)
                }
            },
            drain: || {
                let n = passes.fetch_add(1, Ordering::SeqCst);
                passed_at.lock().unwrap().push(started.elapsed().as_secs());
                async move {
                    match n {
                        0 => Ok(3),
                        1 => Ok(1),
                        2 | 3 => anyhow::bail!("the third and fourth passes fail"),
                        _ => Ok(0),
                    }
                }
            },
            will_retry: |step, _| RETRIED.lock().unwrap().push(step),
        };
        let stopper = async {
            tokio::time::sleep(Duration::from_secs(3602)).await;
            stop.send(true).unwrap();
            std::future::pending::<()>().await
        };
        tokio::time::timeout(Duration::from_secs(4000), async {
            tokio::select! { _ = run(job, shutdown) => {}, _ = stopper => {} }
        })
        .await
        .expect("a shutdown ends the loop");
        assert_eq!(*swept_at.lock().unwrap(), [0, 0, 3600]);
        let passed_at = passed_at.lock().unwrap();
        // Two passes with work and a failed one in the first turn's second, then one every
        // five seconds (the first of them fails too), the last at 3600 s, before the shutdown
        // at 3602 s.
        assert_eq!(passed_at[..5], [0, 0, 0, 5, 10]);
        assert_eq!(passed_at.len(), 3 + 3600 / 5);
        assert_eq!(passed_at.last(), Some(&3600));
        assert_eq!(*RETRIED.lock().unwrap(), ["sweep", "pass", "pass"]);
        // One failed sweep and two failed passes, each under its own loop's name.
        let after = failures();
        assert_eq!([after[0] - before[0], after[1] - before[1]], [1, 2]);
        assert!(crate::telemetry::background_success("same_recording") > 0);
    }
}
