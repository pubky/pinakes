use crate::{
    config::{Config, QueueConfig},
    model::Status,
    resolver::{
        egress::Egress, geo::GeoResolver, osm::OsmResolver, pubky::PubkyResolver, web::WebResolver,
        Resolver, RESOLVE_TIMEOUT,
    },
};
use anyhow::Result;
use futures_util::FutureExt;
use sqlx::{FromRow, PgPool};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::{watch, Mutex, Notify},
    task::JoinSet,
    time::Instant,
};

/// What a lease adds to its batch's deadline, in seconds: time to write the results.
const LEASE_MARGIN_SECS: u64 = 10;
/// How long a batch of `size` links may run: `RESOLVE_TIMEOUT` a link.
fn batch_deadline(size: usize) -> Duration {
    RESOLVE_TIMEOUT * size as u32
}
/// The lease of a claim of `size` links, in seconds: `lease_secs`, or the batch's deadline and
/// `LEASE_MARGIN_SECS` when that is longer, so no other worker claims a row of a batch that
/// still runs.
fn lease_secs(cfg: &QueueConfig, size: usize) -> u64 {
    cfg.lease_secs
        .max(batch_deadline(size).as_secs() + LEASE_MARGIN_SECS)
}

#[derive(Clone, Debug, FromRow)]
pub struct Job {
    pub id: String,
    pub uri: String,
    pub attempts: i32,
    pub generation: i64,
}
/// One job of `resolver`, for tests: the daemon's workers claim through [`claim_sources`].
#[cfg(any(test, feature = "test-util"))]
pub async fn claim(pool: &PgPool, resolver: &str, cfg: &QueueConfig) -> Result<Option<Job>> {
    Ok(claim_batch(pool, resolver, cfg, 1).await?.pop())
}
#[cfg(any(test, feature = "test-util"))]
pub async fn claim_batch(
    pool: &PgPool,
    resolver: &str,
    cfg: &QueueConfig,
    size: usize,
) -> Result<Vec<Job>> {
    claim_sources(pool, &[resolver], cfg, size).await
}
/// Whether somebody references the row of `resource`, as `effective_reference` counts it (an
/// alias's references count for its root, a post's own row for nothing), written against the
/// tables so each probe reads an index: `reference` by resource, `resource_alias` by alias and
/// by root (the view's probes read the same indexes).
macro_rules! referenced {
    () => {
        "(EXISTS(SELECT 1 FROM reference f WHERE f.resource_id=resource.id AND f.kind<>'post') \
            AND NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.alias_id=resource.id) \
          OR EXISTS(SELECT 1 FROM resource_alias a JOIN reference f ON f.resource_id=a.alias_id \
            WHERE a.root_id=resource.id AND f.kind<>'post'))"
    };
}
/// What makes a row of `resource` one a worker may take now: due, not final, not a dead letter,
/// not leased, and not a derived link nothing keeps (every derivation of it has ended and nobody
/// references it; it stays until its cleanup). The claim takes rows by it and the `pending`
/// gauge counts rows by it (`telemetry`), whichever resolver they are for: a row of a route
/// that is switched off is due by it, though no worker runs to claim it.
pub(crate) const CLAIMABLE: &str = concat!(
    "NOT dead_letter AND NOT final AND next_attempt_at<=now() \
    AND (lease_until IS NULL OR lease_until<now()) \
    AND (NOT EXISTS(SELECT 1 FROM resource_derivation d WHERE d.child_id=resource.id) \
      OR EXISTS(SELECT 1 FROM resource_derivation d WHERE d.child_id=resource.id AND (d.expires_at IS NULL OR d.expires_at>now())) \
      OR ",
    referenced!(),
    ")"
);
/// The claim: expedited rows first (`priority_at`), then links never read before overdue
/// refreshes, then by due time. Each route's rows are read on their own, in the order of
/// `resource_claim_order_idx`, up to the batch, and the batch is the first of those: read for
/// all routes at once, every due row of them would be sorted on each claim. Each route locks up to
/// a batch of rows; those not taken are free again when the statement ends, and a claim running
/// beside it meanwhile skips them. A link never read that waits out a retry sorts before every
/// refresh, but its due time is checked on its index entry: a read in claim order passes such
/// rows in the index alone (60,000 of them before 20,000 due refreshes: about 1,500 pages, 10 to
/// 20 ms on PostgreSQL 16).
static CLAIM: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "UPDATE resource SET lease_until=now()+$2*interval '1 second', generation=generation+1 \
        WHERE id IN (SELECT due.id FROM unnest($1::text[]) route(resolver) CROSS JOIN LATERAL \
          (SELECT id,priority_at,resolved_at,next_attempt_at FROM resource WHERE resolver=route.resolver AND {CLAIMABLE} \
            ORDER BY priority_at DESC NULLS LAST,(resolved_at IS NULL) DESC,next_attempt_at,id FOR UPDATE SKIP LOCKED LIMIT $3) due \
          ORDER BY due.priority_at DESC NULLS LAST,(due.resolved_at IS NULL) DESC,due.next_attempt_at,due.id LIMIT $3) \
        RETURNING id,uri,attempts,generation"
    )
});
pub async fn claim_sources(
    pool: &PgPool,
    sources: &[&str],
    cfg: &QueueConfig,
    size: usize,
) -> Result<Vec<Job>> {
    let size = size.clamp(1, 50);
    Ok(sqlx::query_as(&CLAIM)
        .bind(sources)
        .bind(lease_secs(cfg, size) as f64)
        .bind(size as i64)
        .fetch_all(pool)
        .await?)
}

/// `reextract`'s arguments: `all`, `also-on`, or route and card-kind names.
pub fn check_routes(routes: &[String]) -> Result<()> {
    anyhow::ensure!(
        !routes.is_empty(),
        "reextract needs a route, `all` or `also-on`"
    );
    let known: Vec<&str> = crate::resolver::ROUTES
        .iter()
        .chain(crate::resolver::cards::KINDS.iter())
        .copied()
        .collect();
    for route in routes.iter().filter(|r| *r != "all" && *r != "also-on") {
        anyhow::ensure!(
            known.contains(&route.as_str()),
            "unknown route {route}; routes are {}, all or also-on",
            known.join(", ")
        );
    }
    Ok(())
}
/// Queue these resources' also-on lookups now (a fresh run of every source).
async fn queue_also_on(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ids: &[String],
) -> Result<()> {
    sqlx::query("INSERT INTO also_on_dirty(resource_id) SELECT unnest($1::text[]) ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=now(),attempts=0,last_error=NULL")
        .bind(ids)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
/// A row `reextract` reads: its ID, URI and route, and its alias's root and basis.
type ReextractRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);
/// `pinakesd reextract`: re-run `classify` on the selected rows (every row for `all`, else the
/// rows routed to or classified as one of `routes`) and re-queue them now, in batches of 1000.
/// Each loses its HTTP validators and, on the OSM route, its cache entry, so its next fetch
/// re-extracts instead of answering 304 or reading the cache. A row entering or leaving the OSM
/// route swaps its identity envelope and becomes pending, as does an OSM-host URL moving to web
/// (which may hold no facts there); other rows keep their document until the fetch replaces it.
/// Leases are fenced by the generation bump. The re-queued rows' also-on lookups are queued too:
/// a card that comes back unchanged would not run them, and their results may lack a source or
/// a key this build has. `also-on` queues every resource's also-on lookups, without a
/// fetch. A selected alias whose URI a rule now gives another root moves to it, and one no rule
/// names any more answers for itself again and is re-queued (`alias::release`). The daemon must
/// not be running (the caller holds the instance lock).
pub async fn reextract(pool: &PgPool, routes: &[String]) -> Result<u64> {
    check_routes(routes)?;
    if routes.iter().any(|r| r == "also-on") {
        // Every resource but an alias (whose root holds its results), in batches of 1000.
        let mut last = String::new();
        let mut queued = 0;
        loop {
            let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM resource r WHERE id>$1 AND NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.alias_id=r.id) ORDER BY id LIMIT 1000")
                .bind(&last)
                .fetch_all(pool)
                .await?;
            let Some(end) = ids.last().cloned() else {
                break;
            };
            let mut tx = pool.begin().await?;
            queue_also_on(&mut tx, &ids).await?;
            tx.commit().await?;
            queued += ids.len() as u64;
            last = end;
        }
        let rest: Vec<String> = routes.iter().filter(|r| *r != "also-on").cloned().collect();
        return Ok(if rest.is_empty() {
            queued
        } else {
            Box::pin(reextract(pool, &rest)).await?
        });
    }
    let all = routes.iter().any(|r| r == "all");
    // Two passes over every row: the first releases the aliases no rule names any more and
    // re-queues, the second moves aliases. A move follows its new root's own alias
    // (`alias::assign`), so it must never meet one the first pass is still to release, in its
    // batch or a later one.
    let mut total = 0u64;
    for moves in [false, true] {
        total += reextract_pass(pool, routes, all, moves).await?;
    }
    Ok(total)
}
/// One pass of `reextract`: with `moves`, only its alias moves; without, everything else.
async fn reextract_pass(pool: &PgPool, routes: &[String], all: bool, moves: bool) -> Result<u64> {
    let (mut last, mut total) = (String::new(), 0u64);
    loop {
        let rows: Vec<ReextractRow> = sqlx::query_as(
            "SELECT r.id,r.uri,r.resolver,a.root_id,a.basis FROM resource r LEFT JOIN resource_alias a ON a.alias_id=r.id WHERE r.id>$1 ORDER BY r.id LIMIT 1000",
        )
        .bind(&last)
        .fetch_all(pool)
        .await?;
        let Some(end) = rows.last().map(|r| r.0.clone()) else {
            return Ok(total);
        };
        let (mut ids, mut new_routes, mut types, mut osm_ids) = (vec![], vec![], vec![], vec![]);
        let mut aliases = vec![];
        let mut alias_rows = vec![];
        let mut released = vec![];
        for (id, uri, stored, root, basis) in rows {
            // An alias has no route of its own. A selected one whose URI a rule now gives another
            // root moves to it; one no rule names any more (a source that read it as another
            // object's spelling reads it at its own address now) answers for itself again and is
            // re-queued on its route.
            if let Some(root) = root {
                // A link whose source is switched off keeps what that source merged: its rule
                // is only silent, so a weaker one (a tracking parameter) must not move it, and
                // nothing releases it.
                if crate::sources::switched_off(&uri) {
                    if !moves {
                        alias_rows.push(id);
                    }
                    continue;
                }
                let route = crate::resolver::classify(&uri).map(str::to_owned);
                let selected = all || route.as_ref().is_some_and(|r| routes.contains(r));
                match (crate::alias::root(&uri), route) {
                    (Some(alias), _)
                        if selected
                            && crate::model::identity(&alias.root)
                                .is_ok_and(|(named, _, _)| named != root) =>
                    {
                        if moves {
                            aliases.push((id, alias))
                        }
                    }
                    // Only what a rule of this build would name: never a page's canonical or
                    // an official API's answer (no rule of the URI). A rule that names a root
                    // moves those too (above), as a fresh read would follow it.
                    (None, Some(route))
                        if !moves
                            && selected
                            && !matches!(basis.as_deref(), Some("canonical" | "source")) =>
                    {
                        released.push(id.clone());
                        ids.push(id);
                        new_routes.push(route);
                        types.push(None);
                        osm_ids.push(None);
                    }
                    _ if !moves => alias_rows.push(id),
                    _ => {}
                }
                continue;
            }
            if let Some(alias) = crate::alias::root(&uri) {
                if moves && (all || stored.as_ref().is_some_and(|s| routes.contains(s))) {
                    aliases.push((id, alias));
                }
                continue;
            }
            if moves {
                continue;
            }
            // A page its own card promoted to media or activitypub stays on that route: the
            // classifier only knows the URL, not what the page turned out to be.
            let promoted = stored
                .as_deref()
                .filter(|s| matches!(*s, "media" | "activitypub"));
            let route = promoted
                .map(str::to_owned)
                .or_else(|| crate::resolver::classify(&uri).map(str::to_owned))
                .or(stored.clone());
            let Some(route) = route else { continue };
            if !all
                && !routes
                    .iter()
                    .any(|r| Some(r) == stored.as_ref() || *r == route)
            {
                continue;
            }
            let osm = (route == "osm")
                .then(|| crate::links::osm::parse_id(&uri))
                .flatten();
            ids.push(id);
            new_routes.push(route);
            types.push(osm.as_ref().map(|o| o.osm_type.clone()));
            osm_ids.push(osm.map(|o| o.id));
        }
        // An alias row that holds a failure gets an alias's queue state (`alias::CLEAR_QUEUE`).
        if !alias_rows.is_empty() {
            sqlx::query(crate::alias::CLEAR_QUEUE)
                .bind(&alias_rows)
                .execute(pool)
                .await?;
        }
        if !aliases.is_empty() || !released.is_empty() {
            let mut tx = pool.begin().await?;
            crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Shared).await?;
            crate::alias::lock(&mut tx).await?;
            let mut lines = vec![];
            for (id, alias) in &aliases {
                lines.extend(crate::alias::assign(&mut tx, id, alias).await?);
            }
            for id in &released {
                lines.extend(crate::alias::release(&mut tx, id).await?);
            }
            crate::alias::record(&mut tx, lines).await?;
            tx.commit().await?;
            total += aliases.len() as u64;
        }
        if !ids.is_empty() {
            // A reset card drops its venue below: the venue stays held.
            crate::changes::hold_venues(pool, &ids, &[]).await?;
            let mut tx = pool.begin().await?;
            // Many resources' rows, in no particular order.
            crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Exclusive).await?;
            sqlx::query("UPDATE event_fetch SET validators='{}' WHERE resource_id=ANY($1) AND validators<>'{}'")
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE osm_place o SET refresh_at=least(o.refresh_at,now()) FROM resource r WHERE r.id=ANY($1) AND o.osm_type=r.osm_type AND o.osm_id=r.osm_id")
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
            total += sqlx::query(r#"WITH v AS (
                  SELECT v.*,
                    (v.osm_id IS NOT NULL)<>(r.osm_id IS NOT NULL)
                      OR (v.route='web' AND lower(rtrim(r.host,'.')) ~ '(^|[.])(openstreetmap[.]org|osm[.]org)$') AS reset
                  FROM unnest($1::text[],$2::text[],$3::text[],$4::bigint[]) v(id,route,osm_type,osm_id) JOIN resource r ON r.id=v.id)
                UPDATE resource r SET resolver=v.route,osm_type=v.osm_type,osm_id=v.osm_id,
                doc=CASE WHEN v.osm_id IS NOT NULL THEN jsonb_build_object('type','Place','url',r.uri,'osm_id',v.osm_type||'/'||v.osm_id,'source','osm','status','pending')
                  WHEN v.reset THEN '{}'::jsonb ELSE r.doc END,
                type_path=CASE WHEN v.osm_id IS NOT NULL THEN NULL WHEN v.reset THEN '{}' ELSE r.type_path END,
                name=CASE WHEN v.reset THEN NULL ELSE r.name END,
                point=CASE WHEN v.reset THEN NULL ELSE r.point END,
                category=CASE WHEN v.reset THEN NULL ELSE r.category END,
                type=CASE WHEN v.reset THEN NULL ELSE r.type END,
                start_at=CASE WHEN v.reset THEN NULL ELSE r.start_at END,
                end_at=CASE WHEN v.reset THEN NULL ELSE r.end_at END,
                venue_id=CASE WHEN v.reset THEN NULL ELSE r.venue_id END,
                status=CASE WHEN v.reset THEN 'pending' ELSE r.status END,
                resolved_at=CASE WHEN v.reset THEN NULL ELSE r.resolved_at END,
                refresh_at=CASE WHEN v.reset THEN NULL ELSE r.refresh_at END,
                osm_version=CASE WHEN v.reset THEN NULL ELSE r.osm_version END,
                attempts=0,timeout_streak=0,dead_letter=false,final=false,last_error=NULL,
                lease_until=NULL,priority_at=NULL,generation=r.generation+1,next_attempt_at=now()
                FROM v WHERE r.id=v.id"#)
                .bind(&ids).bind(&new_routes).bind(&types).bind(&osm_ids).execute(&mut *tx).await?.rows_affected();
            queue_also_on(&mut tx, &ids).await?;
            tx.commit().await?;
        }
        last = end;
    }
}

pub fn backoff(cfg: &QueueConfig, attempt: u32) -> u64 {
    cfg.backoff_secs
        .saturating_mul(
            1u64.checked_shl(attempt.saturating_sub(1))
                .unwrap_or(u64::MAX),
        )
        .min(cfg.max_backoff_secs)
}
pub async fn failed(pool: &PgPool, job: &Job, cfg: &QueueConfig, error: &str) -> Result<()> {
    failed_as(pool, job, cfg, error, Status::Error).await
}
async fn failed_as(
    pool: &PgPool,
    job: &Job,
    cfg: &QueueConfig,
    error: &str,
    status: Status,
) -> Result<()> {
    let attempt = job.attempts as u32 + 1;
    sqlx::query(r#"UPDATE resource SET attempts=attempts+1, timeout_streak=0, dead_letter=$3, status=$6, lease_until=NULL,priority_at=NULL,
        next_attempt_at=now()+$4*interval '1 second', last_error=$5 WHERE id=$1 AND generation=$2"#)
        .bind(&job.id).bind(job.generation).bind(attempt>=cfg.max_failures).bind(backoff(cfg,attempt) as f64).bind(error).bind(status.as_str()).execute(pool).await?;
    Ok(())
}
/// A fetch that never got an answer from the upstream (`resolver::unreached`: the connection was
/// refused, reset or aborted, or the host unreachable). It says nothing about the link, so it never counts toward
/// the dead letter: it is read again with the queue's backoff, longer each time in a row up to
/// `max_backoff_secs`, for as long as it lasts. The streak is kept in `timeout_streak` while
/// `last_error` is `connect`, never in `attempts`, so it never brings a later answer about the
/// link nearer to the dead letter, and every other outcome starts it over. An accepted card and
/// its status stay; a link with no card yet turns `error` once the streak reaches `max_failures`,
/// and is still read again.
async fn unreached(pool: &PgPool, job: &Job, cfg: &QueueConfig) -> Result<()> {
    let mut tx = pool.begin().await?;
    let streak: Option<i32> = sqlx::query_scalar("SELECT CASE WHEN last_error='connect' THEN timeout_streak ELSE 0 END FROM resource WHERE id=$1 AND generation=$2 FOR NO KEY UPDATE")
        .bind(&job.id)
        .bind(job.generation)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(streak) = streak {
        let streak = streak.saturating_add(1);
        sqlx::query("UPDATE resource SET timeout_streak=$2,status=CASE WHEN $4 AND status='pending' THEN 'error' ELSE status END,lease_until=NULL,priority_at=NULL,last_error='connect',next_attempt_at=now()+$3*interval '1 second' WHERE id=$1")
            .bind(&job.id)
            .bind(streak)
            .bind(backoff(cfg, streak as u32) as f64)
            .bind(streak as u32 >= cfg.max_failures)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}
/// An organiser calendar answered from another origin (`event::adapters::fetch_calendar`): its
/// stored dates and status stay, and it is read again with the queue's backoff, longer each time
/// in a row. The streak is kept in `timeout_streak` while `last_error` is `off_origin`, never in
/// `attempts`, so it never brings a later ordinary failure nearer to the dead letter, and every
/// other answer (a read the platform answers, any failure) starts it over.
async fn off_origin(pool: &PgPool, job: &Job, cfg: &QueueConfig) -> Result<()> {
    let mut tx = pool.begin().await?;
    let streak: Option<i32> = sqlx::query_scalar("SELECT CASE WHEN last_error='off_origin' THEN timeout_streak ELSE 0 END FROM resource WHERE id=$1 AND generation=$2 FOR NO KEY UPDATE")
        .bind(&job.id)
        .bind(job.generation)
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(streak) = streak {
        let streak = streak.saturating_add(1);
        sqlx::query("UPDATE resource SET timeout_streak=$2,lease_until=NULL,priority_at=NULL,last_error='off_origin',next_attempt_at=now()+$3*interval '1 second' WHERE id=$1")
            .bind(&job.id)
            .bind(streak)
            .bind(backoff(cfg, streak as u32) as f64)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}
/// The classes of a service's own answer that it cannot serve now: a 5xx, a 408 or a 429
/// (`sources::retry`, `event::adapters::service::upstream_status`, the egress's 429, a card
/// reader's or Nominatim's), and a host's name egress could not resolve (`dns`,
/// `resolver::unresolved`). The daemon's own waits (`OWN_WAITS`) are not among them.
const UPSTREAM_WAITS: [&str; 4] = ["upstream", "http_4xx", "http_5xx", "dns"];
/// The classes of a service refusing to serve a link it still has (`denied`): its denial streak
/// grows, and a link denied for three days turns `unreachable`. Any other stored class starts the
/// streak over (the schema's `reset_denial_streak` trigger names the same classes; a test holds
/// the two lists equal).
pub const DENIAL_CLASSES: [&str; 2] = ["upstream_denied", "graphql"];
/// The first wait after a social site refused a link (its sign-in wall, a challenge, a 401, 403
/// or 451: the `blocked` card, or a stored card kept through a refusal): a day, doubling with each
/// refusal in a row up to `WALL_BACKOFF_MAX_SECS` ([`wall_backoff`]). Asking a site that refuses
/// the request again soon only makes it refuse longer.
pub const WALL_BACKOFF_SECS: u64 = 86400;
/// The longest wait between two reads of a link its social site keeps refusing: a week.
pub const WALL_BACKOFF_MAX_SECS: u64 = 7 * 86400;
/// The wait after the `streak`-th refusal in a row (1 is the first): `WALL_BACKOFF_SECS`, doubled
/// for each refusal before it, at most `WALL_BACKOFF_MAX_SECS` (1, 2, 4, 7, 7, … days).
pub fn wall_backoff(streak: u32) -> u64 {
    WALL_BACKOFF_SECS
        .saturating_mul(
            1u64.checked_shl(streak.saturating_sub(1))
                .unwrap_or(u64::MAX),
        )
        .min(WALL_BACKOFF_MAX_SECS)
}
/// A social site refused the refresh of a stored card that says more, or of one found gone
/// (`changes::save` kept it): the card and its status stay, nothing is charged, and the link is
/// read again (`refresh_at` and `next_attempt_at`, so it is no overdue refresh) after
/// [`wall_backoff`] of the refusals in a row (the streak is kept in `timeout_streak` while
/// `last_error` is `wall`; a saved `blocked` card continues it, `changes::save`).
async fn refused(pool: &PgPool, job: &Job) -> Result<()> {
    let mut tx = pool.begin().await?;
    let streak: Option<i32> = sqlx::query_scalar("SELECT CASE WHEN last_error='wall' THEN timeout_streak ELSE 0 END FROM resource WHERE id=$1 AND generation=$2 FOR NO KEY UPDATE")
        .bind(&job.id).bind(job.generation).fetch_optional(&mut *tx).await?;
    if let Some(streak) = streak {
        let streak = streak.saturating_add(1);
        sqlx::query("UPDATE resource SET timeout_streak=$2,lease_until=NULL,priority_at=NULL,last_error='wall',refresh_at=now()+$3*interval '1 second',next_attempt_at=now()+$3*interval '1 second' WHERE id=$1")
            .bind(&job.id)
            .bind(streak)
            .bind(wall_backoff(streak as u32) as f64)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}
/// The daemon's own waits, which say nothing about the link and charge nothing: its host budget
/// (`rate_limited`), a cached failure replayed (`discovery_cached`) and the operator's own quota
/// at a service (`quota`: GitHub's token rate limit, Nominatim's 429).
const OWN_WAITS: [&str; 3] = ["rate_limited", "discovery_cached", "quota"];
/// How long a service's failures must last before its link dead-letters (`upstream_wait`): three
/// days, the span after which a denial turns a link `unreachable` (`denied`).
pub const UPSTREAM_OUTAGE_SECS: u64 = 3 * 86400;
/// How long a streak of upstream waits has lasted at least when its `streak`-th failure comes:
/// the queue's backoff of each wait before it (`backoff(cfg, 1..streak)`), counted from the
/// streak's first wait. A longer named wait only made it longer.
pub fn upstream_span(cfg: &QueueConfig, streak: u32) -> u64 {
    let mut span = 0u64;
    for wait in 1..streak {
        let b = backoff(cfg, wait);
        if b >= cfg.max_backoff_secs {
            // Every later wait is the cap.
            return span.saturating_add(b.saturating_mul(u64::from(streak - wait)));
        }
        span = span.saturating_add(b);
    }
    span
}
/// A service that answered 5xx, 408 or 429 (`UPSTREAM_WAITS`): the link is read again after the
/// wait the answer named or the queue's backoff, whichever is longer, the backoff doubling up to
/// `max_backoff_secs` while `last_error` stays one of these classes (the streak is kept in
/// `timeout_streak`; a longer named wait is never cut). A short outage never dead-letters a link:
/// it dead-letters, and turns `error`, only once the failures have lasted `UPSTREAM_OUTAGE_SECS`
/// (`upstream_span` of the streak), and the waits are not `attempts`, so a later failure of
/// another kind is not brought nearer to the dead letter. Until then its status stays (an
/// accepted card is not flipped by busy answers); a link with no card yet shows `error` once the
/// streak reaches `max_failures`, and is still read again, as a refused connection's does.
async fn upstream_wait(
    pool: &PgPool,
    job: &Job,
    cfg: &QueueConfig,
    retry: &crate::resolver::RetryLater,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let streak: Option<i32> = sqlx::query_scalar("SELECT CASE WHEN last_error=ANY($3) THEN timeout_streak ELSE 0 END FROM resource WHERE id=$1 AND generation=$2 FOR NO KEY UPDATE")
        .bind(&job.id).bind(job.generation).bind(&UPSTREAM_WAITS[..]).fetch_optional(&mut *tx).await?;
    if let Some(streak) = streak {
        let streak = streak.saturating_add(1);
        let delay = retry.seconds.max(backoff(cfg, streak as u32));
        let dead = upstream_span(cfg, streak as u32) >= UPSTREAM_OUTAGE_SECS;
        sqlx::query("UPDATE resource SET timeout_streak=$2,dead_letter=$3,status=CASE WHEN $3 OR ($4 AND status='pending') THEN 'error' ELSE status END,lease_until=NULL,priority_at=NULL,last_error=$5,next_attempt_at=now()+$6*interval '1 second' WHERE id=$1")
            .bind(&job.id).bind(streak).bind(dead).bind(streak as u32 >= cfg.max_failures).bind(retry.class).bind(delay as f64).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
async fn timed_out(pool: &PgPool, job: &Job, cfg: &QueueConfig, seconds: u64) -> Result<()> {
    let mut tx = pool.begin().await?;
    let row: Option<(i32, i32)> = sqlx::query_as("SELECT CASE WHEN last_error='timeout' THEN timeout_streak ELSE 0 END,attempts FROM resource WHERE id=$1 AND generation=$2 FOR NO KEY UPDATE")
        .bind(&job.id).bind(job.generation).fetch_optional(&mut *tx).await?;
    if let Some((streak, attempts)) = row {
        let streak = streak.saturating_add(1);
        let charged = streak as u32 > cfg.timeout_grace;
        let attempts = attempts.saturating_add(i32::from(charged));
        let base = cfg.backoff_secs.max(seconds.clamp(1, 3600));
        let delay = base
            .saturating_mul(
                1u64.checked_shl(streak.saturating_sub(1) as u32)
                    .unwrap_or(u64::MAX),
            )
            .min(cfg.max_backoff_secs.max(base));
        sqlx::query("UPDATE resource SET timeout_streak=$2,attempts=$3,dead_letter=$4,status=CASE WHEN $5 THEN 'error' ELSE status END,lease_until=NULL,priority_at=NULL,last_error='timeout',next_attempt_at=now()+$6*interval '1 second' WHERE id=$1")
            .bind(&job.id).bind(streak).bind(attempts).bind(charged && attempts as u32>=cfg.max_failures).bind(charged).bind(delay as f64).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
async fn denied(
    pool: &PgPool,
    job: &Job,
    cfg: &QueueConfig,
    retry: &crate::resolver::RetryLater,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let row: Option<(i32,i32,bool)> = sqlx::query_as("SELECT denial_streak,attempts,coalesce(denied_since<=now()-interval '3 days',false) FROM resource WHERE id=$1 AND generation=$2 FOR NO KEY UPDATE")
        .bind(&job.id).bind(job.generation).fetch_optional(&mut *tx).await?;
    if let Some((streak, attempts, expired)) = row {
        let attempts = attempts.saturating_add(i32::from(expired));
        let delay = if expired {
            backoff(cfg, attempts as u32).max(retry.seconds)
        } else {
            retry.seconds.clamp(1, 3600)
        };
        // Continue recovery probes at normal backoff; denial never dead-letters a
        // shared feed, and accepted facts remain available with an honest status.
        sqlx::query("UPDATE resource SET denial_streak=$2,denied_since=coalesce(denied_since,now()),attempts=$3,status=CASE WHEN $4 THEN 'unreachable' ELSE status END,timeout_streak=0,dead_letter=false,lease_until=NULL,priority_at=NULL,last_error=$5,next_attempt_at=now()+$6*interval '1 second' WHERE id=$1")
            .bind(&job.id).bind(streak.saturating_add(1)).bind(attempts).bind(expired).bind(retry.class).bind(delay as f64).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
/// One link read by its resolver, within `RESOLVE_TIMEOUT`, as the fetch that confirms a
/// missing answer when `confirming` (`egress::confirming`); a panic is an error.
async fn resolve(
    resolver: &dyn Resolver,
    uri: &str,
    confirming: bool,
) -> Result<crate::model::ResourceMeta> {
    let resolve = resolver.resolve(uri);
    let resolve = async {
        if confirming {
            crate::resolver::egress::confirming(resolve).await
        } else {
            resolve.await
        }
    };
    std::panic::AssertUnwindSafe(tokio::time::timeout(RESOLVE_TIMEOUT, resolve))
        .catch_unwind()
        .await
        .map_err(|_| anyhow::anyhow!("resolver panic"))
        .and_then(|r| {
            r.map_err(|_| {
                crate::resolver::RetryLater {
                    class: "timeout",
                    seconds: 60,
                }
                .into()
            })
        })
        .and_then(|r| r)
}
/// One job run alone with the default refresh tiers, for tests: the daemon's workers run every
/// job, single or batched, through `run_batch_config`.
#[cfg(any(test, feature = "test-util"))]
pub async fn run_job(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    job: &Job,
) -> Result<()> {
    // Heap-allocate the large persistence/reconciliation future before composing it
    // with resolver futures, keeping default worker and test thread stacks bounded.
    Box::pin(run_job_inner(pool, resolver, cfg, job)).await
}
#[cfg(any(test, feature = "test-util"))]
async fn run_job_inner(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    job: &Job,
) -> Result<()> {
    // A link a catalogue card holds is built from it, never fetched.
    if crate::catalogue::join::before_fetch(pool, cfg, std::slice::from_ref(job))
        .await
        .is_empty()
    {
        return Ok(());
    }
    let confirming = confirming(pool, std::slice::from_ref(job)).await?;
    let stored = crate::sources::stored(pool, std::slice::from_ref(job)).await?;
    let result = crate::sources::with_stored(stored, resolve(resolver, &job.uri, confirming)).await;
    guarded_finish_job(
        pool,
        resolver,
        cfg,
        &crate::config::RefreshConfig::default(),
        job,
        result,
    )
    .await
}
async fn guarded_finish_job(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    refresh: &crate::config::RefreshConfig,
    job: &Job,
    result: Result<crate::model::ResourceMeta>,
) -> Result<()> {
    // An unchanged page is its accepted document, typed again like a new one (what the also-on
    // sources found since may name or type it). One that carries a finding of a source that no
    // longer gives it (switched off, or its row expired: `media::outdated`) is not: its
    // validators go and the page is read again in full, once.
    let result = match result {
        Err(error) if error.is::<crate::resolver::NotModified>() => {
            let value: Option<serde_json::Value> =
                sqlx::query_scalar("SELECT doc FROM resource_document WHERE id=$1")
                    .bind(&job.id)
                    .fetch_optional(pool)
                    .await?;
            let cached = value
                .ok_or_else(|| anyhow::anyhow!("304 without an accepted document"))
                .and_then(|v| {
                    serde_json::from_value::<crate::model::ResourceMeta>(v).map_err(Into::into)
                })
                .map(|mut doc| {
                    doc.fetched_at = chrono::Utc::now().timestamp_millis();
                    doc
                });
            match cached {
                Ok(doc) if crate::also_on::media::outdated(pool, &job.id, &doc).await? => {
                    sqlx::query("UPDATE event_fetch SET validators='{}' WHERE resource_id=$1 AND validators<>'{}'")
                        .bind(&job.id)
                        .execute(pool)
                        .await?;
                    let confirming = confirming(pool, std::slice::from_ref(job)).await?;
                    let stored = crate::sources::stored(pool, std::slice::from_ref(job)).await?;
                    let read = resolve(resolver, &job.uri, confirming);
                    match crate::sources::with_stored(stored, read).await {
                        Err(error) if error.is::<crate::resolver::NotModified>() => Ok(doc),
                        other => other,
                    }
                }
                other => other,
            }
        }
        other => other,
    };
    // Every finished job, single or batched: a music link's card is typed and named by what it
    // is, whatever its page said, and other services' cards are named after the service.
    let result = match result {
        Ok(mut doc) if crate::music::parse(&job.uri).is_some() => {
            // What the also-on sources said about the artist (a person or a group), if anything.
            let artist = crate::also_on::media::artist_type(pool, &job.id).await?;
            let on_youtube_music = crate::music::on_youtube_music(pool, &job.id, &job.uri).await?;
            crate::music::type_card(
                &job.uri,
                artist.as_ref().map(|(t, _)| t.as_str()),
                on_youtube_music,
                &mut doc,
            );
            if let Some((t, source)) =
                artist.filter(|(t, _)| t == "Person" && doc.type_name == "Person")
            {
                let fingerprint = crate::also_on::media::fingerprint(&[&t]);
                crate::also_on::media::hinted(&mut doc, &source, fingerprint);
            }
            Ok(doc)
        }
        // A card of a service the lookups know is named after it, as its derived links are.
        Ok(mut doc) if doc.status == crate::model::Status::Ok => {
            if let Some(name) = crate::lookups::service_name(&job.uri) {
                doc.site = name.into();
            }
            Ok(doc)
        }
        other => other,
    };
    // The service its URL names, which alone lets it take a service's place on a card.
    let result = result.map(|mut doc| {
        if doc.status == crate::model::Status::Ok {
            doc.service = crate::lookups::service_site(&job.uri);
        }
        doc
    });
    // So is a book, podcast or film link, by what the media sources found (an episode, a title's
    // type).
    let result = match result {
        Ok(mut doc) => {
            let hints = crate::also_on::media::type_hints(pool, std::slice::from_ref(&job.id))
                .await?
                .remove(&job.id)
                .unwrap_or_default();
            crate::also_on::media::type_card(&job.uri, &hints, &mut doc);
            Ok(doc)
        }
        other => other,
    };
    // An enrichment a transient failure left unread keeps what the stored card has of it.
    let result = match result {
        Ok(mut doc) if !doc.unread_enriched.is_empty() || doc.unread_item => {
            let stored: Option<serde_json::Value> =
                sqlx::query_scalar("SELECT doc FROM resource_document WHERE id=$1")
                    .bind(&job.id)
                    .fetch_optional(pool)
                    .await?;
            match stored.and_then(|v| serde_json::from_value::<crate::model::ResourceMeta>(v).ok())
            {
                Some(stored) => doc.keep_enriched(&stored),
                None => {
                    doc.unread_enriched.clear();
                    doc.unread_item = false;
                }
            }
            Ok(doc)
        }
        other => other,
    };
    match std::panic::AssertUnwindSafe(finish_job(pool, resolver, cfg, refresh, job, result))
        .catch_unwind()
        .await
    {
        Ok(result) => result,
        Err(_) => {
            crate::telemetry::parser_error();
            tracing::error!(resource_id=%job.id, resolver=resolver.name(), "job completion panicked");
            failed(pool, job, cfg, "parse").await
        }
    }
}
async fn finish_job(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    refresh: &crate::config::RefreshConfig,
    job: &Job,
    result: Result<crate::model::ResourceMeta>,
) -> Result<()> {
    let slow_cfg;
    let manifest = resolver.manifest_for(&job.uri);
    let cfg = if resolver.name() == "event_platform" && manifest.mode == crate::adapter::Mode::None
    {
        slow_cfg = QueueConfig {
            backoff_secs: cfg.backoff_secs.max(manifest.cadence_floor),
            max_backoff_secs: cfg.max_backoff_secs.max(manifest.cadence_floor),
            ..cfg.clone()
        };
        &slow_cfg
    } else {
        cfg
    };
    if let Err(error) = match result {
        Ok(doc) => save_read(pool, resolver, cfg, refresh, job, doc).await,
        Err(error) => Err(error),
    } {
        record_failure(pool, resolver, cfg, job, error).await?;
    }
    Ok(())
}
/// A read's card saved (`changes::save`), with its next read scheduled ([`schedule`]) and the
/// steps after the save run. A card whose answer was a transient HTTP error is that error.
async fn save_read(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    refresh: &crate::config::RefreshConfig,
    job: &Job,
    mut doc: crate::model::ResourceMeta,
) -> Result<()> {
    if doc.status == Status::Error {
        // Recorded by the answer's status, not as a parser failure.
        let class = match doc.http_status {
            Some(status) if status < 500 => "http_4xx",
            _ => "http_5xx",
        };
        let error = anyhow::Error::new(crate::resolver::ErrorClass(class));
        return Err(match doc.http_status {
            Some(status) => error.context(crate::resolver::Upstream(status)),
            None => error.context("upstream returned a transient HTTP error"),
        });
    }
    let invalid_identifier =
        doc.status == Status::Missing && crate::resolver::cards::invalid_identifier(&job.uri);
    schedule(
        pool,
        resolver,
        cfg,
        refresh,
        job,
        &mut doc,
        invalid_identifier,
    )
    .await?;
    let attrs = match resolver.name() {
        "web" | "official" => crate::sources::attributes(),
        // These routes fall back to the web fetch, whose page hooks may name a source.
        "event" | "event_platform" | "media" | "isbn" | "doi" | "nostr" | "activitypub" => {
            if crate::sources::by_name(&doc.source).is_some() {
                crate::sources::attributes()
            } else {
                crate::resolver::web::ATTRIBUTES
            }
        }
        "pubky" => crate::resolver::pubky_apps::attributes(),
        "geo" => crate::resolver::geo::ATTRIBUTES,
        "osm" => crate::resolver::osm::ATTRIBUTES,
        _ => &[],
    };
    doc.validate(attrs)?;
    crate::changes::save(pool, &job.id, job.generation, &doc, cfg).await?;
    // The save is done. What follows it (the alias its page names, an episode's pages) are
    // transactions of their own: when one fails, what the save wrote stays and the job is
    // no failure.
    let after = std::panic::AssertUnwindSafe(after_save(pool, cfg, job, &doc))
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the steps after the save panicked")));
    if let Err(error) = after {
        crate::telemetry::after_save_failure(resolver.name());
        tracing::warn!(resource_id=%job.id,host=%crate::resolver::log_host(&job.uri),kind=crate::resolver::error_class(&error),resolver=resolver.name(),"a step after the save failed (an alias, an episode's pages)");
        // An accepted card's step has its inputs (the page's canonical, an episode's page)
        // only in a full read: the link is read again, without its validators, no later
        // than `max_backoff_secs` from now and no earlier than it was due anyway. Once an
        // hour at most, so a step that fails every time costs one fetch an hour; no attempt
        // is charged. When this cannot be written either, the step waits for the card's
        // own next full read. A refused read's card (`blocked`) keeps its refusals' wait.
        if doc.status == Status::Ok && doc.attributes.get("blocked").is_none_or(|b| b != "true") {
            let again = async {
                sqlx::query("UPDATE event_fetch SET validators='{}' WHERE resource_id=$1 AND validators<>'{}' AND EXISTS(SELECT 1 FROM resource WHERE id=$1 AND generation=$2)")
                    .bind(&job.id).bind(job.generation).execute(pool).await?;
                sqlx::query("UPDATE resource SET final=false,refresh_at=least(refresh_at,now()+$3*interval '1 second'),next_attempt_at=least(next_attempt_at,now()+$3*interval '1 second') WHERE id=$1 AND generation=$2")
                    .bind(&job.id).bind(job.generation).bind(cfg.max_backoff_secs as f64).execute(pool).await?;
                anyhow::Ok(())
            };
            if let Err(error) = again.await {
                tracing::warn!(resource_id=%job.id,error=%crate::resolver::log_error(&error),"the full re-read after a failed step was not scheduled");
            }
        }
    }
    Ok(())
}
/// When a read card is read next: its route's lifetime, or a missing answer's, then its dates
/// (`scheduler`), what it names (`refresh_by`), a social card's own cadence, and the backoff of
/// an undated card that answers the same.
async fn schedule(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    refresh: &crate::config::RefreshConfig,
    job: &Job,
    doc: &mut crate::model::ResourceMeta,
    invalid_identifier: bool,
) -> Result<()> {
    if resolver.name() != "osm" && !invalid_identifier {
        doc.ttl_secs = if doc.status == Status::Missing {
            cfg.missing_ttl_secs
        } else {
            resolver.refresh_after(doc).as_secs()
        };
    }
    if doc.status == Status::Missing {
        let dates: (
            Option<chrono::DateTime<chrono::Utc>>,
            Option<chrono::DateTime<chrono::Utc>>,
        ) = sqlx::query_as("SELECT start_at,end_at FROM resource WHERE id=$1")
            .bind(&job.id)
            .fetch_one(pool)
            .await?;
        doc.start = doc.start.or(dates.0);
        doc.end = doc.end.or(dates.1);
    }
    if matches!(
        resolver.name(),
        "web"
            | "event"
            | "event_platform"
            | "pubky"
            | "geo"
            | "osm"
            | "media"
            | "isbn"
            | "doi"
            | "nostr"
            | "activitypub"
            | "official"
    ) && (resolver.name() != "official" || doc.status == Status::Ok)
    {
        // On the official route only a card read whole is scheduled by its dates (and final
        // once they passed): a missing answer keeps the `missing_ttl_secs` re-read.
        let now = chrono::Utc::now();
        let mut manifest = resolver.manifest_for(&job.uri);
        if resolver.name() == "osm" {
            manifest.cadence_floor = doc.ttl_secs;
        }
        if doc.status != Status::Missing
            || doc.end.or(doc.start).is_some_and(|end| {
                end.checked_add_signed(chrono::Duration::hours(24))
                    .is_some_and(|at| now >= at)
            })
        {
            let next = if let Some(container) = &doc.container {
                if container.cursor.is_some() {
                    manifest.mode = crate::adapter::Mode::Cursor;
                } else {
                    manifest.mode = crate::adapter::Mode::Container;
                }
                crate::scheduler::container_next(
                    &manifest,
                    container
                        .occurrences
                        .iter()
                        .map(|o| (o.doc.start, o.doc.end)),
                    container.feed_ttl,
                    now,
                    refresh,
                )
            } else {
                if manifest.mode == crate::adapter::Mode::None
                    && resolver.name() == "event_platform"
                {
                    now.checked_add_signed(
                        chrono::Duration::try_seconds(
                            manifest.cadence_floor.min(i64::MAX as u64) as i64
                        )
                        .unwrap_or(chrono::Duration::MAX),
                    )
                } else {
                    crate::scheduler::next(&manifest, doc, now, refresh)
                }
            };
            // An official card keeps its route's lifetime until its date makes it final.
            if resolver.name() != "official" || next.is_none() {
                doc.ttl_secs = next.map_or(0, |at| (at - now).num_seconds().max(0) as u64);
            }
        } else if resolver.name() != "osm" {
            doc.ttl_secs = doc.ttl_secs.max(3600);
        }
    }
    doc.ttl_secs = refresh_by(doc.ttl_secs, doc.refresh_by, chrono::Utc::now());
    if invalid_identifier {
        doc.ttl_secs = 0;
    }
    if crate::resolver::cards::social(doc) {
        doc.ttl_secs = doc
            .ttl_secs
            .min(crate::resolver::cards::social_refresh_secs(doc));
    }
    // An undated card read from its link waits longer each time it answers the same, and a
    // link found gone waits longest (`scheduler::Backoff`, applied by the save): not an
    // event (dated or not), a calendar or feed, social content or a Nostr or ActivityPub
    // profile, a Pubky object (its author edits or deletes it), an OSM object, a point, or a
    // card that names when it changes.
    if matches!(
        resolver.name(),
        "web" | "media" | "isbn" | "doi" | "nostr" | "activitypub" | "official"
    ) && matches!(doc.status, Status::Ok | Status::Missing)
        // An event whose date is not known yet may announce one.
        && !doc.type_path.iter().any(|t| t == "Event")
        && doc.container.is_none()
        && doc.start.is_none()
        && doc.end.is_none()
        && doc.refresh_by.is_none()
        && !invalid_identifier
        && !crate::resolver::cards::social(doc)
        && !crate::resolver::cards::social_profile(resolver.name(), doc)
        // A podcast show's new episodes are no change to its card: it keeps its schedule.
        && doc.episodes.is_none()
        && !doc.type_path.iter().any(|t| t == "PodcastSeries")
        && doc.ttl_secs > 0
    {
        doc.backoff = Some(crate::scheduler::Backoff {
            base: doc.ttl_secs,
            max: refresh.max_secs,
        });
    }
    Ok(())
}
/// A read that failed: logged by host, class and status, and recorded by its class (a wall, a
/// wait, a connection or name lookup that got no answer, a timeout, a parse past its limits, an
/// OSM-host refusal, any other failure).
async fn record_failure(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    job: &Job,
    error: anyhow::Error,
) -> Result<()> {
    // The host, the stored error kind and the upstream status, so a failure can be found by
    // site or by kind; never the error's text, which may hold what an upstream answered.
    // Egress's own wait (the host's budget, a cached failure replayed) is no failure of the
    // link: with a slow host budget every waiting link meets it, so it is logged at debug.
    if error
        .downcast_ref::<crate::resolver::RetryLater>()
        .is_some_and(|r| OWN_WAITS.contains(&r.class))
    {
        tracing::debug!(resource_id=%job.id,host=%crate::resolver::log_host(&job.uri),kind=crate::resolver::error_class(&error),resolver=resolver.name(),"resolution waits for its host");
    } else {
        tracing::warn!(resource_id=%job.id,host=%crate::resolver::log_host(&job.uri),kind=crate::resolver::error_class(&error),status=crate::resolver::status_of(&error).map(|s| s.to_string()).unwrap_or_default(),resolver=resolver.name(),"resolution failed");
    }
    if error.is::<crate::resolver::interstitial::Blocked>() {
        // A challenge page: unreachable, with the normal failure backoff and dead letter.
        // The last accepted document stays; a wall never confirms disappearance.
        failed_as(pool, job, cfg, "wall", Status::Unreachable).await?;
    } else if let Some(retry) = error.downcast_ref::<crate::resolver::RetryLater>() {
        if retry.class == "timeout" {
            timed_out(pool, job, cfg, retry.seconds).await?;
        } else if DENIAL_CLASSES.contains(&retry.class) {
            denied(pool, job, cfg, retry).await?;
        } else if retry.class == "off_origin" {
            off_origin(pool, job, cfg).await?;
        } else if retry.class == "wall" {
            refused(pool, job).await?;
        } else if UPSTREAM_WAITS.contains(&retry.class) {
            upstream_wait(pool, job, cfg, retry).await?;
        } else {
            // The daemon's own waits (`OWN_WAITS`) say nothing new about the link and charge
            // nothing: a refused-connection, upstream-wait or refusal (`wall`) streak stays,
            // so its backoff keeps growing.
            let own = OWN_WAITS.contains(&retry.class);
            sqlx::query("UPDATE resource SET timeout_streak=CASE WHEN $5 AND (last_error IN ('connect','wall') OR last_error=ANY($6)) THEN timeout_streak ELSE 0 END,lease_until=NULL,priority_at=NULL,next_attempt_at=now()+$3*interval '1 second',last_error=CASE WHEN $5 AND (last_error IN ('connect','wall') OR last_error=ANY($6)) THEN last_error ELSE $4 END WHERE id=$1 AND generation=$2")
                .bind(&job.id).bind(job.generation).bind(retry.seconds.clamp(1,3600) as f64).bind(retry.class).bind(own).bind(&UPSTREAM_WAITS[..]).execute(pool).await?;
        }
    } else if crate::resolver::unreached(&error) {
        // A refused, reset or unreachable connection: retried with backoff, never dead-lettered.
        unreached(pool, job, cfg).await?;
    } else if crate::resolver::unresolved(&error) {
        // A host's name that did not resolve (egress's lookup, class `dns`): no answer, but a
        // name may be gone for good, so it waits as an upstream outage does (`upstream_wait`): a
        // short outage leaves a stored card `ok` and its refreshes going, and a name that has
        // not resolved for three days dead-letters.
        let wait = crate::resolver::RetryLater {
            class: "dns",
            seconds: 0,
        };
        upstream_wait(pool, job, cfg, &wait).await?;
    } else if crate::resolver::error_class(&error) == "timeout" {
        timed_out(pool, job, cfg, 60).await?;
    } else if crate::resolver::error_class(&error) == "too_complex" {
        // The parse did not end within its limits, and would not next time: final, with no
        // card (an earlier one is cleared), until a re-extraction revives it.
        crate::changes::clear(pool, &job.id, job.generation, "too_complex").await?;
    } else if crate::resolver::error_class(&error) == "policy"
        && url::Url::parse(&job.uri)
            .ok()
            .and_then(|u| u.host_str().map(crate::resolver::osm::osm_host))
            .unwrap_or(false)
    {
        // Web refuses every OSM-host page that is not an object or a location link before any
        // fetch. The refusal is local and permanent: store it once as final, not toward
        // dead-letter; a later routing change revives it through the reroute trigger.
        sqlx::query("UPDATE resource SET status='error',attempts=attempts+1,timeout_streak=0,dead_letter=false,final=true,lease_until=NULL,priority_at=NULL,last_error='unsupported',next_attempt_at='infinity' WHERE id=$1 AND generation=$2")
            .bind(&job.id).bind(job.generation).execute(pool).await?;
    } else {
        let mut cfg = cfg.clone();
        if resolver.name() == "geo"
            || error
                .downcast_ref::<crate::resolver::ErrorClass>()
                .is_some_and(|c| c.0 == "policy")
        {
            cfg.max_failures = 1;
        }
        failed(pool, job, &cfg, crate::resolver::error_class(&error)).await?;
    }
    Ok(())
}
/// What follows a saved card: its alias and, for a podcast episode, its pages.
async fn after_save(
    pool: &PgPool,
    cfg: &QueueConfig,
    job: &Job,
    doc: &crate::model::ResourceMeta,
) -> Result<()> {
    #[cfg(test)]
    tests::maybe_fail_after_save(&job.uri)?;
    // A deleted OSM object whose successor the OSM catalogue found on evidence: its link becomes
    // an alias of the successor's (`catalogue::osm::follow`), while the catalogue is on.
    if cfg.osm_catalogue && doc.status == Status::Missing && doc.source == "osm" {
        if let Some(object) = crate::links::osm::parse_id(&job.uri) {
            if let Some(new) =
                crate::catalogue::osm::successor(pool, &object.osm_type, object.id).await?
            {
                crate::catalogue::osm::follow(pool, &object.key(), &new).await?;
            }
        }
    }
    // An official API names the object's root (`source_root`), or the page names itself (its
    // head canonical, or the end of an all-permanent redirect chain) up to a trailing slash
    // and tracking, or as the other spelling of its event on a platform that gives each
    // event two (`alias::event_spelling`): the link is an alias of that URL, which is fetched
    // in its place from now on. Other claimed URLs are never candidates.
    if doc.status == Status::Ok {
        if let Some(alias) = doc
            .source_root
            .as_deref()
            .and_then(|root| crate::alias::source(&job.uri, root))
            .or_else(|| {
                doc.alias_candidates
                    .iter()
                    .find_map(|a| crate::alias::canonical(&job.uri, a))
                    .or_else(|| {
                        doc.event_spellings
                            .iter()
                            .find_map(|a| crate::alias::event_spelling(&job.uri, a))
                    })
            })
        {
            let mut tx = pool.begin().await?;
            crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Shared).await?;
            crate::alias::lock(&mut tx).await?;
            // The generation fence covers the alias too: a stale job writes nothing.
            let current: Option<String> = sqlx::query_scalar(
                "SELECT id FROM resource WHERE id=$1 AND generation=$2 FOR NO KEY UPDATE",
            )
            .bind(&job.id)
            .bind(job.generation)
            .fetch_optional(&mut *tx)
            .await?;
            if current.is_some() {
                let line = crate::alias::assign(&mut tx, &job.id, &alias).await?;
                crate::alias::record(&mut tx, line.into_iter().collect()).await?;
            }
            tx.commit().await?;
        }
        // A podcast episode read from its feed item: the page the item links, on the feed's
        // own site, becomes an alias of this card, and a page it no longer names lets go
        // (`episodes::join_page`, `episodes::release_pages`).
        if doc.episode_item {
            let page = doc.episode_page.as_deref();
            crate::episodes::release_pages(pool, &job.id, job.generation, page, false).await?;
            if let Some(page) = page {
                crate::episodes::join_page(pool, &job.id, job.generation, &job.uri, page).await?;
            }
        }
    } else if doc.status == Status::Missing && crate::episodes::names_an_item(&job.uri) {
        // The item has left its feed: the pages joined to its card answer for themselves.
        crate::episodes::release_pages(pool, &job.id, job.generation, None, true).await?;
    }
    Ok(())
}
/// A batch run with the default refresh tiers, for tests and the e2e stack.
#[cfg(any(test, feature = "test-util"))]
pub async fn run_batch(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    jobs: &[Job],
) -> Result<()> {
    run_batch_config(
        pool,
        resolver,
        cfg,
        &crate::config::RefreshConfig::default(),
        jobs,
    )
    .await
}
/// Whether any of `jobs` is the fetch that confirms a missing answer (one missing answer, not
/// yet `missing`): it must ask the upstream again, never take a cached failure as the second.
async fn confirming(pool: &PgPool, jobs: &[Job]) -> Result<bool> {
    let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM resource WHERE id=ANY($1) AND missing_streak>0 AND status<>'missing')")
        .bind(&ids)
        .fetch_one(pool)
        .await?)
}
async fn run_batch_config(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    refresh: &crate::config::RefreshConfig,
    jobs: &[Job],
) -> Result<()> {
    let deadline = batch_deadline(jobs.len());
    run_batch_within(pool, resolver, cfg, refresh, jobs, deadline).await
}
/// `run_batch_config` with the batch's deadline given. A batch that passes it is a timeout for
/// each of its jobs, as a resolver's own timeout is (`timed_out`: the first `timeout_grace` in a
/// row charge no attempt), and is not counted as a parser error.
async fn run_batch_within(
    pool: &PgPool,
    resolver: &dyn Resolver,
    cfg: &QueueConfig,
    refresh: &crate::config::RefreshConfig,
    jobs: &[Job],
    deadline: Duration,
) -> Result<()> {
    // The links catalogue cards hold are built from them, never fetched.
    let fetched = crate::catalogue::join::before_fetch(pool, cfg, jobs).await;
    if fetched.is_empty() {
        return Ok(());
    }
    let jobs = &fetched[..];
    let uris = jobs.iter().map(|j| j.uri.clone()).collect::<Vec<_>>();
    let confirming = confirming(pool, jobs).await?;
    let resolve = async {
        let resolve = std::panic::AssertUnwindSafe(resolver.resolve_batch(&uris)).catch_unwind();
        if confirming {
            crate::resolver::egress::confirming(resolve).await
        } else {
            resolve.await
        }
    };
    let resolve = crate::sources::with_stored(crate::sources::stored(pool, jobs).await?, resolve);
    let results = tokio::time::timeout(deadline, resolve).await;
    let late = results.is_err();
    let results = match results {
        Ok(Ok(results)) if results.len() == jobs.len() => results,
        Err(_) => jobs
            .iter()
            .map(|_| {
                Err(crate::resolver::RetryLater {
                    class: "timeout",
                    seconds: 60,
                }
                .into())
            })
            .collect(),
        _ => jobs
            .iter()
            .map(|_| Err(anyhow::anyhow!("batch panic or invalid response count")))
            .collect(),
    };
    if !late
        && results.iter().any(|r| {
            r.as_ref()
                .is_err_and(|e| !e.is::<crate::resolver::NotModified>())
        })
    {
        crate::telemetry::parser_error();
    }
    let class = results.iter().find_map(|r| match r {
        Err(e) if !e.is::<crate::resolver::NotModified>() => {
            Some(crate::resolver::error_class(e).to_owned())
        }
        Ok(doc) if matches!(doc.status, Status::Unreachable | Status::Error) => Some(
            if doc.status == Status::Unreachable {
                "http_4xx"
            } else {
                "http_5xx"
            }
            .into(),
        ),
        _ => None,
    });
    // The source's health is bookkeeping: when it cannot be written, the jobs still finish.
    if crate::telemetry::last_fetch().is_some() {
        let source = resolver.manifest_for(&jobs[0].uri).source;
        if crate::source::outcome(pool, &source, class.as_deref())
            .await
            .is_err()
        {
            tracing::warn!(
                source = %source,
                class = class.as_deref().unwrap_or("ok"),
                host = %crate::resolver::log_host(&jobs[0].uri),
                "source health not recorded"
            );
        }
    }
    // Every job of the batch is finished, whichever one fails; the first failure is returned.
    let mut failure = None;
    for (job, result) in jobs.iter().zip(results) {
        if let Err(error) = guarded_finish_job(pool, resolver, cfg, refresh, job, result).await {
            if failure.is_some() {
                tracing::error!(resource_id = %job.id, error = %crate::resolver::log_error(&error), "queue persistence failed");
            } else {
                failure = Some(error);
            }
        }
    }
    failure.map_or(Ok(()), Err)
}
/// The links one refusal puts off at most (`AuthorBudget::admit_or_spread`). Fixed: it bounds
/// one statement's row writes, and a longer backlog is put off a batch at a time.
const SPREAD_BATCH: i64 = 1000;
/// The sponsors of the job for `$1`: the authors of its references and its aliases', and of the
/// references of the pages it is derived from, or the deriving adapter where nobody references
/// the page. The view is read by arrays of ids: a probe by value reaches its indexes, a join to
/// it would read every reference. At most 10,000 references of the link are read, and as many of
/// its pages': a link with more is sponsored by the authors of those.
const SPONSORS: &str = "WITH inputs AS (SELECT $1::text AS id UNION SELECT alias_id FROM resource_alias WHERE root_id=$1),
    parents AS (SELECT d.parent_id,d.adapter FROM inputs i JOIN resource_derivation d ON d.child_id=i.id),
    parent_refs AS (SELECT f.resource_id,f.author FROM effective_reference f WHERE f.resource_id=ANY(ARRAY(SELECT parent_id FROM parents)) LIMIT 10000)
    SELECT DISTINCT author FROM (
        (SELECT f.author FROM effective_reference f WHERE f.resource_id=ANY(ARRAY(SELECT id FROM inputs)) LIMIT 10000)
        UNION ALL SELECT author FROM parent_refs
        UNION ALL SELECT 'adapter:'||p.adapter FROM parents p WHERE NOT EXISTS(SELECT 1 FROM parent_refs f WHERE f.resource_id=p.parent_id)
    ) sponsors ORDER BY author";
/// Limits new work attributable to a public author, across both resolver kinds.
#[derive(Default)]
pub struct AuthorBudget(Mutex<HashMap<String, Instant>>);
impl AuthorBudget {
    /// Whether `job` may run now: one of its sponsors has budget left. A refused job goes back
    /// to the queue for when the first of them has.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn admit(&self, pool: &PgPool, job: &Job, rate: f64) -> Result<bool> {
        Ok(self.admit_or_spread(pool, job, rate).await?.is_none())
    }
    /// `admit`; for a refused job, the other due links it put off (`Some`). A refused job's
    /// sponsors are all over budget, so the other due links only they tagged would be refused
    /// in turn, one claim each, ahead of every other author's links: each is given its turn at
    /// the sponsors' rate instead, in one statement, and the queue goes on with the others'.
    /// Links with another sponsor (an alias, a derived link's parent, another author) are left
    /// to their own claim.
    async fn admit_or_spread(&self, pool: &PgPool, job: &Job, rate: f64) -> Result<Option<u64>> {
        let authors: Vec<String> = sqlx::query_scalar(SPONSORS)
            .bind(&job.id)
            .fetch_all(pool)
            .await?;
        if authors.is_empty() {
            return Ok(None);
        }
        let now = Instant::now();
        let mut budgets = self.0.lock().await;
        budgets.retain(|_, next| *next > now);
        // Any referring author can sponsor the shared fetch; never charge it once per reference.
        let author = authors.iter().find(|a| !budgets.contains_key(*a));
        if let Some(author) = author {
            budgets.insert(author.clone(), now + Duration::from_secs_f64(1.0 / rate));
            return Ok(None);
        }
        let delay = authors
            .iter()
            .filter_map(|a| budgets.get(a))
            .min()
            .expect("nonempty authors")
            .duration_since(now);
        drop(budgets);
        let updated = sqlx::query("UPDATE resource SET lease_until=NULL,next_attempt_at=now()+$3*interval '1 second' WHERE id=$1 AND generation=$2")
            .bind(&job.id).bind(job.generation).bind(delay.as_secs_f64()).execute(pool).await?;
        if updated.rows_affected() == 0 {
            return Ok(Some(0));
        }
        // The n-th of the other due links waits n turns of the sponsors' budgets after the job,
        // `SPREAD_BATCH` of them at a time (the next refusal takes the next), in claim order.
        // Rows a worker holds are passed over, and so are `geo:` links, which no budget covers.
        // When a plain link is refused, expedited links stay untouched so a single lookup is
        // still tried first; when an expedited link is refused, the author's other expedited
        // links (keeping their `priority_at`) and plain links take turns behind it too. A
        // refused derived link or alias's root waits its own turn and moves no other: it is
        // moved by no refusal itself, so it would put the others off again at each of its own.
        let spread = sqlx::query(
            "WITH due AS (
                SELECT r.id,r.priority_at,r.resolved_at,r.next_attempt_at FROM resource r
                WHERE r.id<>$1 AND NOT r.final AND NOT r.dead_letter AND r.next_attempt_at<=now()
                  AND (r.lease_until IS NULL OR r.lease_until<now())
                  AND r.resolver IS DISTINCT FROM 'geo'
                  AND (r.priority_at IS NULL OR (SELECT j.priority_at IS NOT NULL FROM resource j WHERE j.id=$1))
                  AND r.id IN (SELECT f.resource_id FROM reference f WHERE f.author=ANY($2) AND f.kind<>'post')
                  AND NOT EXISTS(SELECT 1 FROM reference f WHERE f.resource_id=r.id AND f.kind<>'post' AND f.author<>ALL($2))
                  AND NOT EXISTS(SELECT 1 FROM resource_derivation d WHERE d.child_id=r.id)
                  AND NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.root_id=r.id)
                  AND NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.alias_id=r.id)
                  AND NOT EXISTS(SELECT 1 FROM resource_derivation d WHERE d.child_id=$1)
                  AND NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.root_id=$1)
                ORDER BY r.priority_at DESC NULLS LAST,(r.resolved_at IS NULL) DESC,r.next_attempt_at,r.id LIMIT $5
                FOR UPDATE OF r SKIP LOCKED
            ), turns AS (
                SELECT id,row_number() OVER (ORDER BY priority_at DESC NULLS LAST,(resolved_at IS NULL) DESC,next_attempt_at,id) AS n FROM due
            )
            UPDATE resource SET next_attempt_at=now()+($3+turns.n*$4)*interval '1 second' FROM turns WHERE resource.id=turns.id",
        )
        .bind(&job.id)
        .bind(&authors)
        .bind(delay.as_secs_f64())
        .bind(1.0 / (rate * authors.len() as f64))
        .bind(SPREAD_BATCH)
        .execute(pool)
        .await;
        // The refused job is back in the queue either way: a deferral that failed puts nothing
        // off, and the other links are refused at their own claims.
        Ok(Some(match spread {
            Ok(done) => done.rows_affected(),
            Err(error) => {
                let error = anyhow::Error::from(error);
                tracing::warn!(error=%crate::resolver::log_error(&error),"an over-budget author's other links were not put off");
                0
            }
        }))
    }
}

/// The queue's workers on `egress`: the daemon's one, whose per-host budgets the also-on sources
/// share, or a test stack's injected transport.
pub fn spawn_with_egress(
    pool: PgPool,
    mut config: Config,
    wake: Arc<Notify>,
    shutdown: watch::Receiver<bool>,
    metrics: Arc<crate::telemetry::Metrics>,
    egress: Egress,
) -> Result<JoinSet<()>> {
    config.queue.groups = config.groups.clone();
    config.queue.catalogues = crate::catalogue::join::joinable(&config.catalogues);
    config.queue.osm_catalogue = config.catalogues.enabled(crate::catalogue::Catalogue::Osm);
    let mut workers = JoinSet::new();
    let authors = Arc::new(AuthorBudget::default());
    let mut resolvers: Vec<(Arc<dyn Resolver>, crate::config::ResolverConfig)> = vec![];
    let osm = Arc::new(
        OsmResolver::new(pool.clone(), config.osm.clone())?
            .with_catalogue(config.catalogues.enabled(crate::catalogue::Catalogue::Osm)),
    );
    let events = config.event.enabled.then(|| {
        Arc::new(crate::event::service::EventService {
            pool: pool.clone(),
            config: config.event.clone(),
            osm: osm.clone(),
        })
    });
    if config.web.enabled {
        resolvers.push((
            Arc::new(WebResolver {
                oembed_policy: config.media.oembed,
                cards: Some(Arc::new(config.cards.clone())),
                events: events.clone(),
                egress: egress.clone(),
                config: config.web.clone(),
            }),
            config.web.clone(),
        ));
    }
    if let Some(events) = events.clone().filter(|_| config.event.adapters.enabled) {
        resolvers.push((
            Arc::new(crate::event::adapters::service::PlatformResolver {
                web: WebResolver {
                    oembed_policy: config.media.oembed,
                    cards: Some(Arc::new(config.cards.clone())),
                    egress: egress.clone(),
                    config: config.web.clone(),
                    events: Some(events),
                },
            }),
            config.web.clone(),
        ));
    }
    if let Some(events) = events.clone().filter(|_| config.event.calendars) {
        resolvers.push((
            Arc::new(crate::event::service::CalendarResolver {
                web: WebResolver {
                    oembed_policy: config.media.oembed,
                    cards: Some(Arc::new(config.cards.clone())),
                    egress: egress.clone(),
                    config: config.web.clone(),
                    events: Some(events),
                },
            }),
            config.web.clone(),
        ));
    }
    for kind in crate::resolver::cards::KINDS {
        if config.cards.resolver(kind).enabled {
            let mut resolver = crate::resolver::cards::CardResolver::new(
                kind,
                Arc::new(config.clone()),
                egress.clone(),
            );
            // Only the official route places job-board workplaces; the other card routes keep
            // `events: None` so media/activitypub web fallbacks do not parse events or Wikipedia.
            if kind == "official" {
                resolver.web.events = events.clone();
            }
            resolvers.push((Arc::new(resolver), config.cards.resolver(kind).clone()));
        }
    }
    if config.pubky.enabled {
        resolvers.push((
            Arc::new(PubkyResolver::new(config.pubky.clone(), egress)?),
            config.pubky.clone(),
        ));
    }
    if config.geo.enabled {
        resolvers.push((
            Arc::new(GeoResolver),
            crate::config::ResolverConfig {
                concurrency: 1,
                requests_per_second: 100.0,
                ..Default::default()
            },
        ));
    }
    if config.osm.enabled {
        resolvers.push((
            osm,
            crate::config::ResolverConfig {
                concurrency: 1,
                requests_per_second: config.osm.requests_per_second,
                ttl_secs: config.osm.ttl_secs,
                enabled: true,
                ..Default::default()
            },
        ));
    }
    for (resolver, budget) in resolvers {
        // Every source this resolver reads has its series from the start, at 0, so its first
        // drift, 429 or cancellation is a rise an alert reads.
        for manifest in resolver.manifests() {
            metrics.source_series(&manifest);
        }
        crate::telemetry::after_save_series(resolver.name());
        let rate = Arc::new(Mutex::new(Instant::now()));
        for _ in 0..budget.concurrency {
            let worker = Worker {
                pool: pool.clone(),
                resolver: resolver.clone(),
                requests_per_second: budget.requests_per_second,
                cfg: config.queue.clone(),
                refresh: config.refresh.clone(),
                canary: config.canary.clone(),
                authors: authors.clone(),
                metrics: metrics.clone(),
                wake: wake.clone(),
                rate: rate.clone(),
            };
            workers.spawn(worker.run(shutdown.clone()));
        }
    }
    Ok(workers)
}

/// One worker of a resolver; the resolver's workers share its pacing slot (`rate`).
struct Worker {
    pool: PgPool,
    resolver: Arc<dyn Resolver>,
    requests_per_second: f64,
    cfg: QueueConfig,
    refresh: crate::config::RefreshConfig,
    canary: crate::config::CanaryConfig,
    authors: Arc<AuthorBudget>,
    metrics: Arc<crate::telemetry::Metrics>,
    wake: Arc<Notify>,
    rate: Arc<Mutex<Instant>>,
}
impl Worker {
    /// Until shutdown: wait for the pacing slot, run a due canary or claim a batch, and run it.
    /// Shutdown ends the wait for the slot at once, and a worker that has its slot claims
    /// nothing once the daemon stops (`next`). A canary and a claimed batch are finished
    /// first, so no row stays leased with no worker and no job stops between its save and the
    /// steps that follow it. A daemon whose shutdown grace ends first drops the worker
    /// where it is: a job cut off before its save is read again when its lease runs out; one
    /// cut off after it keeps the card it saved, and the steps after the save wait for its
    /// next full read (a read the site answers 304 does not run them; a card the save made
    /// final waits for a new reference, whose read may be answered 304 too, or
    /// `pinakesd reextract`, which reads it in full).
    async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut canary_check = Instant::now();
        while !*shutdown.borrow() {
            // Only the wait for the pacing slot is cut off: a claim is a row already leased.
            let slot = tokio::select! {
                _ = shutdown.changed() => break,
                slot = self.pace() => slot,
            };
            let jobs = self.next(&mut canary_check, slot, &shutdown).await;
            if jobs.is_empty() {
                continue;
            }
            self.finish(&jobs, slot).await;
        }
    }
    /// Wait for the resolver's pacing slot and take it: the instant the next one is free.
    async fn pace(&self) -> Instant {
        let mut next = self.rate.lock().await;
        tokio::time::sleep_until(*next).await;
        *next = Instant::now() + Duration::from_secs_f64(1.0 / self.requests_per_second);
        *next
    }
    /// Give the pacing slot `slot` back, unless another worker has taken the next one since.
    async fn give_back(&self, slot: Instant) {
        let mut next = self.rate.lock().await;
        if *next == slot {
            *next = Instant::now();
        }
    }
    /// The next batch; none when a canary ran instead, the queue held nothing due (after a
    /// short wait), the claim failed or the daemon is stopping. `slot` is the pacing slot this
    /// worker took. A daemon told to stop (a signal, a lost instance lock, a task that ended)
    /// while the worker had its slot runs no canary and claims nothing: the slot is given
    /// back. When the stop comes while a claim is on its way, what it leased (a canary, the
    /// batch's rows) is released, not run.
    async fn next(
        &self,
        canary_check: &mut Instant,
        slot: Instant,
        shutdown: &watch::Receiver<bool>,
    ) -> Vec<Job> {
        let (pool, resolver) = (&self.pool, self.resolver.as_ref());
        if Instant::now() >= *canary_check && !*shutdown.borrow() {
            *canary_check = Instant::now() + Duration::from_secs(60);
            // One suspension for the manifests whose canary may not run, one claim among the rest.
            let (allowed, refused): (Vec<_>, Vec<_>) = resolver
                .manifests()
                .into_iter()
                .partition(|m| resolver.canary_allowed_for(m));
            let refused: Vec<&str> = refused.iter().map(|m| m.source.as_str()).collect();
            if let Err(e) = crate::canary::suspend(pool, &refused).await {
                tracing::warn!(error=%crate::resolver::log_error(&e),"canary suspension failed");
            }
            match crate::canary::claim_due(pool, &allowed, &self.canary).await {
                Ok(Some((manifest, generation))) if *shutdown.borrow() => {
                    if let Err(e) = crate::canary::release(pool, manifest, generation).await {
                        tracing::warn!(error=%crate::resolver::log_error(&e),"a canary claimed while stopping keeps its lease until it runs out");
                    }
                }
                Ok(Some((manifest, generation))) => {
                    if let Err(e) = crate::canary::run_manifest(
                        pool,
                        resolver,
                        manifest,
                        &self.canary,
                        &self.metrics,
                        generation,
                    )
                    .await
                    {
                        tracing::warn!(error=%crate::resolver::log_error(&e),"canary bookkeeping failed");
                    }
                    return vec![];
                }
                Err(e) => {
                    tracing::warn!(error=%crate::resolver::log_error(&e),"canary claim failed")
                }
                _ => {}
            }
        }
        if *shutdown.borrow() {
            self.give_back(slot).await;
            return vec![];
        }
        let sources = resolver.queue_sources();
        match claim_sources(pool, &sources, &self.cfg, resolver.batch_size()).await {
            Ok(jobs) if !jobs.is_empty() && *shutdown.borrow() => {
                // Fenced by the claim's generation: a row claimed again since is left alone.
                for job in &jobs {
                    if let Err(e) = sqlx::query(
                        "UPDATE resource SET lease_until=NULL WHERE id=$1 AND generation=$2",
                    )
                    .bind(&job.id)
                    .bind(job.generation)
                    .execute(pool)
                    .await
                    {
                        tracing::warn!(resource_id=%job.id,error=%crate::resolver::log_error(&e),"a row claimed while stopping keeps its lease until it runs out");
                    }
                }
                self.give_back(slot).await;
                vec![]
            }
            Ok(jobs) if !jobs.is_empty() => jobs,
            Ok(_) => {
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
                vec![]
            }
            Err(e) => {
                tracing::error!(error=%crate::resolver::log_error(&e),"queue claim failed");
                tokio::time::sleep(Duration::from_secs(1)).await;
                vec![]
            }
        }
    }
    /// Run a claimed batch, or put it back when its first job's author is over budget. `slot`
    /// is the pacing slot this worker took for it.
    async fn finish(&self, jobs: &[Job], slot: Instant) {
        let (pool, resolver) = (&self.pool, self.resolver.as_ref());
        let result = async {
            let refused = if resolver.name() == "geo" {
                None
            } else {
                let rate = self.cfg.author_requests_per_second;
                self.authors.admit_or_spread(pool, &jobs[0], rate).await?
            };
            let Some(spread) = refused else {
                let manifest = resolver.manifest_for(&jobs[0].uri);
                let run = run_batch_config(pool, resolver, &self.cfg, &self.refresh, jobs);
                let (result, _) = crate::telemetry::observe(&self.metrics, &manifest, run).await;
                return result;
            };
            for job in jobs.iter().skip(1) {
                sqlx::query("UPDATE resource SET lease_until=NULL,next_attempt_at=now()+interval '1 second' WHERE id=$1 AND generation=$2").bind(&job.id).bind(job.generation).execute(pool).await?;
            }
            // The refusal fetched nothing. When it put the author's other links off, the next
            // claim finds another author's link: it need not wait for the pacing slot, which
            // is given back unless another worker has taken the next one since.
            if spread > 0 {
                self.give_back(slot).await;
            }
            anyhow::Ok(())
        }
        .await;
        if let Err(e) = result {
            tracing::error!(error=%crate::resolver::log_error(&e),"queue persistence failed");
        }
    }
}

/// The seconds to a card's next fetch when it changes by itself at `by` (an incident expires, an
/// auction ends): no later than then, and at least a minute away. A card otherwise final (`0`)
/// is fetched then too.
fn refresh_by(
    ttl: u64,
    by: Option<chrono::DateTime<chrono::Utc>>,
    now: chrono::DateTime<chrono::Utc>,
) -> u64 {
    let Some(by) = by else { return ttl };
    let seconds = (by - now).num_seconds().max(60) as u64;
    if ttl == 0 {
        seconds
    } else {
        ttl.min(seconds)
    }
}
#[cfg(test)]
mod refresh_by_tests {
    use super::refresh_by;
    use chrono::{Duration, Utc};

    #[test]
    fn a_card_that_changes_by_itself_is_fetched_again_then() {
        let now = Utc::now();
        let week = 7 * 86400;
        // An incident expiring in two hours, on a card refreshed weekly: in two hours.
        assert_eq!(refresh_by(week, Some(now + Duration::hours(2)), now), 7200);
        // A deadline after the next fetch changes nothing; none at all neither.
        assert_eq!(refresh_by(3600, Some(now + Duration::days(3)), now), 3600);
        assert_eq!(refresh_by(week, None, now), week);
        // A deadline passed or a moment away: in a minute. A final card is fetched then too.
        assert_eq!(refresh_by(week, Some(now - Duration::hours(1)), now), 60);
        assert_eq!(refresh_by(0, Some(now + Duration::hours(1)), now), 3600);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ResourceMeta;

    /// Links whose steps after the save fail, standing in for a database error there.
    static FAILS_AFTER_SAVE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    pub(super) fn maybe_fail_after_save(uri: &str) -> Result<()> {
        let fails = FAILS_AFTER_SAVE.lock().unwrap();
        anyhow::ensure!(!fails.iter().any(|u| u == uri), "the alias step failed");
        Ok(())
    }

    /// A web resolver whose site refuses the read: the link's `blocked` card.
    struct Refused;
    #[async_trait::async_trait]
    impl Resolver for Refused {
        fn name(&self) -> &'static str {
            "web"
        }
        fn matches(&self, _: &str) -> bool {
            true
        }
        async fn resolve(&self, uri: &str) -> Result<ResourceMeta> {
            Ok(crate::sources::social::blocked(
                ResourceMeta::new(uri, "web", 100),
                crate::sources::social::Shape::Post,
                "after-save.example.org",
            ))
        }
        fn refresh_after(&self, _: &ResourceMeta) -> Duration {
            Duration::from_secs(100)
        }
    }
    /// A web resolver that answers a page after `0` (never, within a test, when it is long).
    struct After(Duration);
    #[async_trait::async_trait]
    impl Resolver for After {
        fn name(&self) -> &'static str {
            "web"
        }
        fn matches(&self, _: &str) -> bool {
            true
        }
        async fn resolve(&self, uri: &str) -> Result<ResourceMeta> {
            tokio::time::sleep(self.0).await;
            let mut doc = ResourceMeta::new(uri, "web", 100);
            doc.name = Some("A page".into());
            Ok(doc)
        }
        fn refresh_after(&self, _: &ResourceMeta) -> Duration {
            Duration::from_secs(100)
        }
    }
    async fn claimed(pool: &PgPool, uri: &str) -> Job {
        let id = crate::store::ensure_resource(pool, uri).await.unwrap();
        sqlx::query("UPDATE resource SET orphaned_at=NULL WHERE id=$1")
            .bind(&id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO reference(resource_id,kind,author,label,object_path,created_at,unit_key) VALUES($1,'tag',$2,'t','/pub/t/'||$1,now(),'tag:t')")
            .bind(&id)
            .bind("y".repeat(52))
            .execute(pool)
            .await
            .unwrap();
        let job = claim(pool, "web", &QueueConfig::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.id, id);
        job
    }
    async fn row(pool: &PgPool, id: &str) -> (String, i32, i32, bool, Option<String>) {
        sqlx::query_as(
            "SELECT status,attempts,timeout_streak,dead_letter,last_error FROM resource WHERE id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// The daemon's path (a batch): a job that passes its deadline is a timeout, which the first
    /// `timeout_grace` times charges no attempt, whatever the resolver.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_batch_past_its_deadline_is_a_timeout_not_a_parse_failure(pool: PgPool) {
        let cfg = QueueConfig::default();
        let job = claimed(&pool, "https://slow.example.org/page").await;
        let slow = After(Duration::from_secs(3600));
        run_batch_within(
            &pool,
            &slow,
            &cfg,
            &Default::default(),
            std::slice::from_ref(&job),
            Duration::from_millis(50),
        )
        .await
        .unwrap();
        assert_eq!(
            row(&pool, &job.id).await,
            ("pending".into(), 0, 1, false, Some("timeout".into()))
        );
    }

    /// A late batch is not counted as a parser error either: the fetch it made keeps its own
    /// outcome in `pinakes_fetch_total`.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_batch_past_its_deadline_counts_no_parser_error(pool: PgPool) {
        /// A page fetched and answered 200, whose reading then never ends.
        struct Stuck;
        #[async_trait::async_trait]
        impl Resolver for Stuck {
            fn name(&self) -> &'static str {
                "web"
            }
            fn matches(&self, _: &str) -> bool {
                true
            }
            async fn resolve(&self, _: &str) -> Result<ResourceMeta> {
                let mut fetch = crate::telemetry::FetchGuard::start();
                fetch.status(200);
                drop(fetch);
                std::future::pending().await
            }
            fn refresh_after(&self, _: &ResourceMeta) -> Duration {
                Duration::from_secs(100)
            }
        }
        let cfg = QueueConfig::default();
        let job = claimed(&pool, "https://stuck.example.org/page").await;
        let metrics = crate::telemetry::Metrics::new().unwrap();
        let refresh = crate::config::RefreshConfig::default();
        let run = run_batch_within(
            &pool,
            &Stuck,
            &cfg,
            &refresh,
            std::slice::from_ref(&job),
            Duration::from_millis(50),
        );
        let (result, fetches) =
            crate::telemetry::observe(&metrics, &Stuck.manifest_for(&job.uri), run).await;
        result.unwrap();
        assert_eq!(
            fetches.iter().map(|f| f.outcome).collect::<Vec<_>>(),
            ["ok"]
        );
        assert_eq!(
            row(&pool, &job.id).await,
            ("pending".into(), 0, 1, false, Some("timeout".into()))
        );
    }

    /// A web page, read at once: one with no dates, whose next read is a week away, or an
    /// event that ended last year, which the save makes final.
    struct Page {
        ended: bool,
    }
    #[async_trait::async_trait]
    impl Resolver for Page {
        fn name(&self) -> &'static str {
            "web"
        }
        fn matches(&self, _: &str) -> bool {
            true
        }
        async fn resolve(&self, uri: &str) -> Result<ResourceMeta> {
            let mut doc = ResourceMeta::new(uri, "web", 100);
            doc.name = Some("A page".into());
            if self.ended {
                doc.end = Some(chrono::Utc::now() - chrono::Duration::days(365));
            }
            Ok(doc)
        }
        fn refresh_after(&self, _: &ResourceMeta) -> Duration {
            Duration::from_secs(7 * 86400)
        }
    }
    /// A link's validators (`None` without a row), whether it is final, and the seconds to its
    /// next attempt and its refresh (`None` for never).
    async fn schedule(
        pool: &PgPool,
        id: &str,
    ) -> (Option<serde_json::Value>, bool, Option<f64>, Option<f64>) {
        sqlx::query_as(
            "SELECT e.validators,r.final,
                CASE WHEN isfinite(r.next_attempt_at) THEN extract(epoch FROM r.next_attempt_at-now())::float8 END,
                extract(epoch FROM r.refresh_at-now())::float8
             FROM resource r LEFT JOIN event_fetch e ON e.resource_id=r.id WHERE r.id=$1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }
    async fn with_validators(pool: &PgPool, job: &Job) {
        sqlx::query(
            "INSERT INTO event_fetch(resource_id,validators) VALUES($1,'{\"etag\":\"x\"}')",
        )
        .bind(&job.id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A refused read's card (`blocked`) whose step after the save fails keeps its refusals' wait
    /// (a day): it is not read again within the hour as an accepted card is.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_blocked_card_keeps_its_wait_after_a_failed_step(pool: PgPool) {
        // The `blocked` fact is a social source's.
        if !crate::test_support::needs_attributes(&["blocked"]) {
            return;
        }
        let uri = "https://after-save.example.org/refused";
        let job = claimed(&pool, uri).await;
        FAILS_AFTER_SAVE.lock().unwrap().push(uri.into());
        let failures = crate::telemetry::after_save_failures("web");
        run_batch(
            &pool,
            &Refused,
            &QueueConfig::default(),
            std::slice::from_ref(&job),
        )
        .await
        .unwrap();
        assert!(crate::telemetry::after_save_failures("web") > failures);
        let (_, is_final, again, refresh) = schedule(&pool, &job.id).await;
        assert!(!is_final);
        let day = 86_340.0..=86_460.0;
        assert!(again.is_some_and(|s| day.contains(&s)), "{again:?}");
        assert!(refresh.is_some_and(|s| day.contains(&s)), "{refresh:?}");
    }

    /// A failure in what follows the save (the alias a page names) leaves the saved card as it
    /// is: `ok`, with no attempt charged. The link is read again in full (its validators are
    /// gone) within `max_backoff_secs`, so the step runs again: a card whose next read was a
    /// week away, and one the save made final.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_failure_after_the_save_leaves_the_saved_card(pool: PgPool) {
        let cfg = QueueConfig::default();
        let soon = 1.0..=cfg.max_backoff_secs as f64 + 1.0;
        for (uri, ended) in [
            ("https://after-save.example.org/page", false),
            ("https://after-save.example.org/ended", true),
        ] {
            let job = claimed(&pool, uri).await;
            with_validators(&pool, &job).await;
            FAILS_AFTER_SAVE.lock().unwrap().push(uri.into());
            let failures = crate::telemetry::after_save_failures("web");
            run_batch(&pool, &Page { ended }, &cfg, std::slice::from_ref(&job))
                .await
                .unwrap();
            assert_eq!(
                row(&pool, &job.id).await,
                ("ok".into(), 0, 0, false, None),
                "{uri}"
            );
            let (validators, is_final, again, refresh) = schedule(&pool, &job.id).await;
            assert_eq!(validators, Some(serde_json::json!({})), "{uri}");
            assert!(!is_final, "{uri} is final: it would never be read again");
            assert!(again.is_some_and(|s| soon.contains(&s)), "{uri}: {again:?}");
            assert!(
                refresh.is_some_and(|s| soon.contains(&s)),
                "{uri}: {refresh:?}"
            );
            let name: Option<String> = sqlx::query_scalar("SELECT name FROM resource WHERE id=$1")
                .bind(&job.id)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(name.as_deref(), Some("A page"), "{uri}");
            // The failure is counted, by resolver.
            assert!(
                crate::telemetry::after_save_failures("web") > failures,
                "{uri}"
            );
        }
    }

    /// What the test above measures against: with no failing step, the first page's next read
    /// is a week away and the ended event is final.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_saved_card_keeps_its_own_schedule(pool: PgPool) {
        let cfg = QueueConfig::default();
        let week = 7.0 * 86400.0;
        for (uri, ended) in [
            ("https://saved.example.org/page", false),
            ("https://saved.example.org/ended", true),
        ] {
            let job = claimed(&pool, uri).await;
            with_validators(&pool, &job).await;
            run_batch(&pool, &Page { ended }, &cfg, std::slice::from_ref(&job))
                .await
                .unwrap();
            let (validators, is_final, again, refresh) = schedule(&pool, &job.id).await;
            assert_eq!(validators, Some(serde_json::json!({"etag": "x"})), "{uri}");
            if ended {
                assert!(is_final && again.is_none() && refresh.is_none(), "{uri}");
            } else {
                assert!(!is_final, "{uri}");
                assert!(
                    again.is_some_and(|s| (week - 60.0..=week).contains(&s)),
                    "{uri}: {again:?}"
                );
            }
        }
    }
    /// A due link somebody references, not claimed.
    async fn due(pool: &PgPool, uri: &str) -> String {
        let job = claimed(pool, uri).await;
        sqlx::query("UPDATE resource SET lease_until=NULL WHERE id=$1")
            .bind(&job.id)
            .execute(pool)
            .await
            .unwrap();
        job.id
    }
    /// A web worker whose pacing slot is `slot`.
    fn worker(pool: &PgPool, slot: Instant) -> Worker {
        Worker {
            pool: pool.clone(),
            resolver: Arc::new(After(Duration::ZERO)),
            requests_per_second: 1.0,
            cfg: QueueConfig::default(),
            refresh: Default::default(),
            canary: Default::default(),
            authors: Default::default(),
            metrics: Arc::new(crate::telemetry::Metrics::new().unwrap()),
            wake: Default::default(),
            rate: Arc::new(Mutex::new(slot)),
        }
    }
    /// A link's lease (whether it has one) and its generation.
    async fn lease(pool: &PgPool, id: &str) -> (bool, i64) {
        sqlx::query_as("SELECT lease_until IS NOT NULL,generation FROM resource WHERE id=$1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Until a statement of this database waits for a lock on `table`.
    async fn waits_for(pool: &PgPool, table: &str) {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation=$1::regclass \
                 AND database=(SELECT oid FROM pg_database WHERE datname=current_database())",
            )
            .bind(table)
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    /// Both, to their ends, within half a minute: a claim that never waits fails its test.
    async fn both<A, B>(
        a: impl std::future::Future<Output = A>,
        b: impl std::future::Future<Output = B>,
    ) -> (A, B) {
        tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(a, b) })
            .await
            .expect("the claim waits for the table, then ends")
    }

    /// A daemon told to stop after a worker took its pacing slot (a signal, a lost instance
    /// lock): the worker leases nothing, starts no canary and gives its slot back. The same
    /// worker, not stopping, claims the link.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_stopping_worker_claims_nothing(pool: PgPool) {
        let id = due(&pool, "https://stopping.example.org/page").await;
        let before = lease(&pool, &id).await;
        assert!(!before.0);
        let slot = Instant::now() + Duration::from_secs(3600);
        let worker = worker(&pool, slot);
        let (stop, shutdown) = watch::channel(false);
        stop.send(true).unwrap();
        // A canary is due as well: the web route has one, first seen now.
        let mut canary_check = Instant::now();
        let jobs = worker.next(&mut canary_check, slot, &shutdown).await;
        assert!(jobs.is_empty());
        assert_eq!(lease(&pool, &id).await, before, "no lease, no claim");
        let canaries: i64 = sqlx::query_scalar("SELECT count(*) FROM source_state")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(canaries, 0, "no canary was seeded or claimed");
        assert!(
            *worker.rate.lock().await <= Instant::now(),
            "the slot is back"
        );

        let (_running, shutdown) = watch::channel(false);
        let mut later = Instant::now() + Duration::from_secs(3600);
        let jobs = worker.next(&mut later, slot, &shutdown).await;
        assert_eq!(jobs.len(), 1);
        assert_eq!(lease(&pool, &id).await, (true, before.1 + 1));
    }

    /// The stop comes while the claim is on its way (the statement waits for a table lock
    /// here): the row it leased is released at once, unread, and can be claimed again.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_claim_that_lands_after_the_stop_is_released(pool: PgPool) {
        let id = due(&pool, "https://stopping.example.org/in-flight").await;
        let generation = lease(&pool, &id).await.1;
        let slot = Instant::now() + Duration::from_secs(3600);
        let worker = worker(&pool, slot);
        let (stop, shutdown) = watch::channel(false);
        let mut held = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE resource IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *held)
            .await
            .unwrap();
        let mut later = Instant::now() + Duration::from_secs(3600);
        let next = worker.next(&mut later, slot, &shutdown);
        let release = async {
            waits_for(&pool, "resource").await;
            stop.send(true).unwrap();
            held.commit().await.unwrap();
        };
        let (jobs, ()) = both(next, release).await;
        assert!(jobs.is_empty(), "the batch is not run");
        // Claimed (its generation moved) and released.
        assert_eq!(lease(&pool, &id).await, (false, generation + 1));
        assert!(
            *worker.rate.lock().await <= Instant::now(),
            "the slot is back"
        );
        let again = claim(&pool, "web", &QueueConfig::default()).await.unwrap();
        assert_eq!(again.map(|job| job.id), Some(id));
    }

    /// The same for a canary: one claimed as the stop comes (its claim waits for a table lock
    /// here) is released, not run, and stays due.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_canary_claimed_as_the_stop_comes_is_released(pool: PgPool) {
        sqlx::query(
            "INSERT INTO source_state(source,canary_due_at) VALUES('web',now()-interval '1 hour')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let slot = Instant::now() + Duration::from_secs(3600);
        let worker = worker(&pool, slot);
        let (stop, shutdown) = watch::channel(false);
        let mut held = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE source_state IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *held)
            .await
            .unwrap();
        let mut canary_check = Instant::now();
        let next = worker.next(&mut canary_check, slot, &shutdown);
        let release = async {
            waits_for(&pool, "source_state").await;
            stop.send(true).unwrap();
            held.commit().await.unwrap();
        };
        let (jobs, ()) = both(next, release).await;
        assert!(jobs.is_empty());
        // Claimed (its generation moved), released, not run (no result, no new due time).
        let canary: (bool, i64, bool, bool) = sqlx::query_as(
            "SELECT canary_lease_until IS NULL,canary_generation,canary_at IS NULL,canary_due_at<now() FROM source_state WHERE source='web'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(canary, (true, 1, true, true));
        assert!(
            *worker.rate.lock().await <= Instant::now(),
            "the slot is back"
        );
    }

    /// The sponsors as a join to the view finds them: what [`SPONSORS`] must mean.
    const JOINED_SPONSORS: &str = "WITH inputs AS (SELECT $1::text AS id UNION SELECT alias_id FROM resource_alias WHERE root_id=$1)
        SELECT DISTINCT author FROM (
            SELECT f.author FROM inputs i JOIN effective_reference f ON f.resource_id=i.id
            UNION ALL SELECT f.author FROM inputs i JOIN resource_derivation d ON d.child_id=i.id JOIN effective_reference f ON f.resource_id=d.parent_id
            UNION ALL SELECT 'adapter:'||d.adapter FROM inputs i JOIN resource_derivation d ON d.child_id=i.id WHERE NOT EXISTS(SELECT 1 FROM effective_reference f WHERE f.resource_id=d.parent_id)
        ) sponsors ORDER BY author";

    /// 2,000 links with 5 references each (one a post's own row), 200 of them aliases of
    /// others, 300 derived from referenced, aliased or unreferenced pages, 50 aliases derived
    /// from pages only their aliases' references keep, statistics taken:
    /// every link's sponsors are the join's, and the statement reads the job's references (and
    /// its aliases' and pages') by index, never every reference.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_sponsors_read_the_jobs_references_alone(pool: PgPool) {
        let mut seed = pool.acquire().await.unwrap();
        for statement in [
            "SET session_replication_role = replica",
            "INSERT INTO resource(id,uri) SELECT md5('r'||n),'https://example.org/'||n FROM generate_series(1,2200) n",
            // Links 1801..2000 are aliases of links 1..200.
            "INSERT INTO resource_alias(alias_id,root_id,basis) SELECT md5('r'||(1800+n)),md5('r'||n),'canonical' FROM generate_series(1,200) n",
            // Links 2001..2100 have no references.
            "INSERT INTO reference(resource_id,kind,author,label,object_path,created_at) \
               SELECT md5('r'||n),(ARRAY['tag','reply','embed','post','tag'])[k],lpad((n*7+k)::text,52,'y'),CASE WHEN k IN (1,5) THEN 't' END, \
                 '/pub/app/'||n||'/'||k,timestamptz '2026-01-01'+(n*5+k)*interval '1 minute' FROM generate_series(1,2000) n,generate_series(1,5) k",
            // Links 1001..1300 derived from pages 1..100 (roots), 1801..1900 (aliases) and
            // 2001..2100 (nobody's).
            "INSERT INTO resource_derivation(parent_id,child_id,adapter) SELECT md5('r'||p),md5('r'||(1000+n)),'ical' \
               FROM generate_series(1,300) n,LATERAL (SELECT CASE WHEN n<=100 THEN n WHEN n<=200 THEN 1700+n ELSE 1800+n END AS p) x",
            // Links 2101..2150 have no references of their own; their aliases 2151..2200 have.
            // The aliases 1951..2000 (of links 151..200) are derived from them.
            "INSERT INTO resource_alias(alias_id,root_id,basis) SELECT md5('r'||(2150+n)),md5('r'||(2100+n)),'canonical' FROM generate_series(1,50) n",
            "INSERT INTO reference(resource_id,kind,author,object_path,created_at) SELECT md5('r'||(2150+n)),'embed',lpad(n::text,52,'z'),'/pub/app/a/'||n,'2026-03-01' FROM generate_series(1,50) n",
            "INSERT INTO resource_derivation(parent_id,child_id,adapter) SELECT md5('r'||(2100+n)),md5('r'||(1950+n)),'ical' FROM generate_series(1,50) n",
            "RESET session_replication_role",
            "ANALYZE",
        ] {
            sqlx::query(statement).execute(&mut *seed).await.unwrap();
        }
        drop(seed);
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM resource ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        for id in &ids {
            let mut found = Vec::new();
            for sql in [SPONSORS, JOINED_SPONSORS] {
                let authors: Vec<String> = sqlx::query_scalar(sql)
                    .bind(id)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
                found.push(authors);
            }
            assert_eq!(found[0], found[1], "{id}");
        }
        // A derived link of an aliased page, an alias's root, a derived link of nobody's page,
        // the root of an alias derived from a page only its alias's references keep; each with
        // a plan for its value and with the generic plan a prepared statement may switch to.
        let mut conn = pool.acquire().await.unwrap();
        sqlx::raw_sql(&format!("PREPARE sponsors(text) AS {SPONSORS}"))
            .execute(&mut *conn)
            .await
            .unwrap();
        for (n, mode) in [1150, 1, 1250, 151]
            .into_iter()
            .flat_map(|n| [(n, "force_custom_plan"), (n, "force_generic_plan")])
        {
            sqlx::raw_sql(&format!("SET plan_cache_mode = {mode}"))
                .execute(&mut *conn)
                .await
                .unwrap();
            let plan: serde_json::Value = sqlx::query_scalar(&format!(
                "EXPLAIN (ANALYZE, FORMAT JSON) EXECUTE sponsors(md5('r{n}'))"
            ))
            .fetch_one(&mut *conn)
            .await
            .unwrap();
            let (mut rows, mut seq) = (0.0, false);
            fn walk(node: &serde_json::Value, rows: &mut f64, seq: &mut bool) {
                let n = |k: &str| node[k].as_f64().unwrap_or(0.0);
                if node["Relation Name"] == "reference" {
                    *rows += (n("Actual Rows") + n("Rows Removed by Filter")) * n("Actual Loops");
                    *seq |= node["Node Type"] == "Seq Scan";
                }
                for child in node["Plans"].as_array().into_iter().flatten() {
                    walk(child, rows, seq);
                }
            }
            walk(&plan[0]["Plan"], &mut rows, &mut seq);
            assert!(!seq && rows <= 100.0, "r{n} {mode}: {rows} rows\n{plan}");
        }
    }

    /// A link with 12,000 authors, on its own or on the page it is derived from, is sponsored by
    /// as many as one read of 10,000 references finds: the read does not grow with the link.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_sponsors_read_a_bounded_number_of_references(pool: PgPool) {
        let mut seed = pool.acquire().await.unwrap();
        for statement in [
            "SET session_replication_role = replica",
            "INSERT INTO resource(id,uri) SELECT md5(n),'https://example.org/'||n FROM unnest(ARRAY['page','entry']) n",
            "INSERT INTO resource_derivation(parent_id,child_id,adapter) VALUES(md5('page'),md5('entry'),'ical')",
            "INSERT INTO reference(resource_id,kind,author,object_path,created_at) \
               SELECT md5('page'),'embed',lpad(n::text,52,'y'),'/pub/app/'||n,'2026-01-01' FROM generate_series(1,12000) n",
            "RESET session_replication_role",
            "ANALYZE",
        ] {
            sqlx::query(statement).execute(&mut *seed).await.unwrap();
        }
        drop(seed);
        for link in ["page", "entry"] {
            let id: String = sqlx::query_scalar("SELECT md5($1)")
                .bind(link)
                .fetch_one(&pool)
                .await
                .unwrap();
            let authors: Vec<String> = sqlx::query_scalar(SPONSORS)
                .bind(&id)
                .fetch_all(&pool)
                .await
                .unwrap();
            assert_eq!(authors.len(), 10_000, "{link}");
        }
    }

    /// The claim's reference test, alone.
    const REFERENCED: &str = referenced!();
    /// What it stands for: a row of the view.
    const VIEWED: &str =
        "EXISTS(SELECT 1 FROM effective_reference f WHERE f.resource_id=resource.id)";

    /// The claim's reference test reads the tables and means what the view means: over direct,
    /// alias and post references it is true for the same rows, and the claim's condition takes
    /// the same rows with either. Every link here but the calendar is a derived link whose
    /// derivation has ended, so only a reference makes it claimable.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_claim_reads_references_as_the_view_counts_them(pool: PgPool) {
        // Each link, what references it (`-` nothing), and the link it is an alias of.
        let links = [
            ("calendar", "-", None),
            ("unreferenced", "-", None),
            ("tagged", "tag", None),
            ("replied-and-embedded", "reply embed", None),
            ("post-only", "post", None),
            ("post-and-collection", "post collection", None),
            // An alias's references count for its root, and not for itself.
            ("root-of-tagged-alias", "-", None),
            ("tagged-alias", "tag", Some("root-of-tagged-alias")),
            ("root-of-post-alias", "-", None),
            ("post-alias", "post", Some("root-of-post-alias")),
            ("tagged-root-of-bare-alias", "tag", None),
            ("bare-alias", "-", Some("tagged-root-of-bare-alias")),
            ("post-root-of-embedded-alias", "post", None),
            (
                "embedded-alias",
                "embed",
                Some("post-root-of-embedded-alias"),
            ),
            // An alias of an alias: each reference counts one step up, as the view reads it.
            ("top", "-", None),
            ("middle", "tag", Some("top")),
            ("bottom", "tag", Some("middle")),
        ];
        let uri = |name: &str| format!("https://references.example.org/{name}");
        let mut ids = std::collections::HashMap::new();
        for (name, _, _) in links {
            let id = if name == "calendar" {
                crate::store::ensure_resource(&pool, &uri(name)).await
            } else {
                crate::store::derive_resource(&pool, &uri("calendar"), &uri(name), "test", 100)
                    .await
                    .map(|id| id.expect("a derived link"))
            };
            ids.insert(name, id.unwrap());
        }
        for (name, kinds, root) in links {
            for (n, kind) in kinds.split(' ').filter(|k| *k != "-").enumerate() {
                sqlx::query("INSERT INTO reference(resource_id,kind,author,label,object_path,created_at) VALUES($1,$2,$3,CASE WHEN $2='tag' THEN 't' END,$4,now())")
                    .bind(&ids[name])
                    .bind(kind)
                    .bind("y".repeat(52))
                    .bind(format!("/pub/app/{name}/{n}"))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            if let Some(root) = root {
                sqlx::query(
                    "INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,'canonical')",
                )
                .bind(&ids[name])
                .bind(&ids[root])
                .execute(&pool)
                .await
                .unwrap();
            }
        }
        sqlx::query("UPDATE resource_derivation SET expires_at=now()-interval '1 hour'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE resource SET resolver='web',final=false,dead_letter=false,lease_until=NULL,next_attempt_at=now()-interval '1 second'")
            .execute(&pool)
            .await
            .unwrap();
        let names = |ids_found: Vec<String>| {
            let mut found: Vec<&str> = ids
                .iter()
                .filter(|(_, id)| ids_found.contains(id))
                .map(|(name, _)| *name)
                .collect();
            found.sort_unstable();
            found
        };
        let referenced = [
            "middle",
            "post-and-collection",
            "post-root-of-embedded-alias",
            "replied-and-embedded",
            "root-of-tagged-alias",
            "tagged",
            "tagged-root-of-bare-alias",
            "top",
        ];
        for test in [REFERENCED, VIEWED] {
            let found: Vec<String> =
                sqlx::query_scalar(&format!("SELECT id FROM resource WHERE {test}"))
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(names(found), referenced, "{test}");
        }
        // The claim's whole condition, with the view in the test's place, takes the same rows.
        assert!(CLAIMABLE.contains(REFERENCED));
        let mut claimable = referenced.to_vec();
        claimable.push("calendar");
        claimable.sort_unstable();
        for condition in [CLAIMABLE.to_owned(), CLAIMABLE.replace(REFERENCED, VIEWED)] {
            let found: Vec<String> =
                sqlx::query_scalar(&format!("SELECT id FROM resource WHERE {condition}"))
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(names(found), claimable, "{condition}");
        }
        let jobs = claim_batch(&pool, "web", &QueueConfig::default(), 50)
            .await
            .unwrap();
        assert_eq!(
            names(jobs.into_iter().map(|job| job.id).collect()),
            claimable
        );
    }

    /// Every scan of `reference` in a plan: its node type and the condition its index reads by
    /// (an index scan's, or a bitmap scan's, which its heap scan repeats).
    fn reference_scans(plan: &serde_json::Value, found: &mut Vec<(String, String)>) {
        if plan["Relation Name"] == "reference" {
            let condition = plan["Index Cond"]
                .as_str()
                .or(plan["Recheck Cond"].as_str())
                .unwrap_or_default();
            found.push((
                plan["Node Type"].as_str().unwrap_or_default().to_owned(),
                condition.to_owned(),
            ));
        }
        for child in plan["Plans"].as_array().into_iter().flatten() {
            reference_scans(child, found);
        }
    }

    /// With few rows due among many waiting, the claim still reads about the rows it takes: a
    /// read in claim order would walk every waiting row's index entry of the route
    /// (`resource_claim_order_idx` cannot bound `next_attempt_at`), so it reads by due time
    /// (`resource_queue_idx`). 20,000 `web` rows due tomorrow, 3 due now; the pages its scans of
    /// `resource` read themselves (their subplans' set aside) are counted: about 300 in claim
    /// order, a few by due time. The plan is the planner's choice: CI runs PostgreSQL 16
    /// (`scripts/ci/setup-postgres`), and 17 chooses the same.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_claim_with_few_rows_due_reads_few_rows(pool: PgPool) {
        fn blocks(plan: &serde_json::Value) -> f64 {
            plan["Shared Hit Blocks"].as_f64().unwrap_or_default()
                + plan["Shared Read Blocks"].as_f64().unwrap_or_default()
        }
        fn resource_blocks(plan: &serde_json::Value) -> f64 {
            let children = plan["Plans"].as_array().cloned().unwrap_or_default();
            // Scans alone: the update's own pages are its writes of the rows taken.
            let scan = plan["Node Type"]
                .as_str()
                .is_some_and(|node| node.ends_with("Scan"));
            let own = if scan && plan["Relation Name"] == "resource" {
                blocks(plan) - children.iter().map(blocks).sum::<f64>()
            } else {
                0.0
            };
            own + children.iter().map(resource_blocks).sum::<f64>()
        }
        for statement in [
            "INSERT INTO resource(id,uri,resolver,next_attempt_at) SELECT md5('w'||n),'https://example.org/w'||n,'web',now()+interval '1 day' FROM generate_series(1,20000) n",
            "INSERT INTO resource(id,uri,resolver,next_attempt_at) SELECT md5('d'||n),'https://example.org/d'||n,'web',now()-interval '1 minute' FROM generate_series(1,3) n",
            "INSERT INTO reference(resource_id,kind,author,label,object_path,created_at) SELECT id,'tag',repeat('a',52),'t','/pub/app/t/'||id,now() FROM resource",
            "VACUUM ANALYZE",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let mut tx = pool.begin().await.unwrap();
        let plan: serde_json::Value = sqlx::query_scalar(&format!(
            "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {}",
            *CLAIM
        ))
        .bind(vec!["web"])
        .bind(60.0)
        .bind(8_i64)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        drop(tx);
        let read = resource_blocks(&plan[0]["Plan"]);
        assert!(read <= 60.0, "{read} resource pages read: {plan}");
    }

    /// A claim over several routes takes its batch in one order across them: expedited rows
    /// first, then links never read, then by due time, whichever route a row is on; the routes'
    /// own reads in claim order give the same batch as one read of them all.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_claim_over_several_routes_keeps_one_order(pool: PgPool) {
        for statement in [
            // A referenced row of each kind on each route; `id` breaks ties as the claim does.
            "INSERT INTO resource(id,uri,resolver,next_attempt_at,resolved_at,priority_at) VALUES \
              (md5('w-due'),'https://example.org/w-due','web',now()-interval '3 hours',now()-interval '1 day',NULL), \
              (md5('w-new'),'https://example.org/w-new','web',now()-interval '1 hour',NULL,NULL), \
              (md5('e-due'),'https://example.org/e-due','event',now()-interval '4 hours',now()-interval '1 day',NULL), \
              (md5('e-fast'),'https://example.org/e-fast','event',now()-interval '1 minute',now()-interval '1 day',now()), \
              (md5('m-later'),'https://example.org/m-later','media',now()+interval '1 hour',NULL,NULL)",
            "INSERT INTO reference(resource_id,kind,author,label,object_path,created_at) SELECT id,'tag',repeat('a',52),'t','/pub/app/t/'||id,now() FROM resource",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let cfg = QueueConfig::default();
        let jobs = claim_sources(&pool, &["web", "event", "media"], &cfg, 3)
            .await
            .unwrap();
        // The batch is a set (the claim's rows come back in no order): the three first in claim
        // order. Not yet due: never taken. The fourth goes to the next claim.
        let mut uris: Vec<&str> = jobs.iter().map(|j| j.uri.as_str()).collect();
        uris.sort_unstable();
        assert_eq!(
            uris,
            [
                "https://example.org/e-due",
                "https://example.org/e-fast",
                "https://example.org/w-new"
            ]
        );
        let next = claim_sources(&pool, &["web", "event", "media"], &cfg, 3)
            .await
            .unwrap();
        assert_eq!(
            next.iter().map(|j| j.uri.as_str()).collect::<Vec<_>>(),
            ["https://example.org/w-due"]
        );
    }

    /// The claim and the `pending` gauge find a row's references through the reference index,
    /// one probe by resource for the row and one for each alias of it: neither reads every
    /// reference for a row. 56,000 references of 25,000 links, 2,000 of them derived links
    /// whose derivation has ended (500 nothing references, 500 referenced through an alias
    /// alone). `work_mem` is at its smallest, as it is next to a production table: the
    /// references do not fit a hash the planner could build in one pass, so its plan is the
    /// probe each row gets. The plan is the planner's choice: CI runs PostgreSQL 16
    /// (`scripts/ci/setup-postgres`), and 17 chooses the same.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_reference_probe_reads_an_index(pool: PgPool) {
        // Seeded on one connection without triggers: what they keep up (grouping, scores) plays
        // no part here.
        let mut seed = pool.acquire().await.unwrap();
        for statement in [
            "SET session_replication_role = replica",
            "INSERT INTO resource(id,uri,resolver,next_attempt_at) SELECT md5('r'||n),'https://example.org/r'||n,'web',now()-interval '1 second' FROM generate_series(1,20000) n",
            "INSERT INTO resource(id,uri,resolver,next_attempt_at) SELECT md5('a'||n),'https://example.org/a'||n,'web',now()-interval '1 second' FROM generate_series(1,5000) n",
            "INSERT INTO resource_alias(alias_id,root_id,basis) SELECT md5('a'||n),md5('r'||n),'canonical' FROM generate_series(1,5000) n",
            "INSERT INTO reference(resource_id,kind,author,label,object_path,created_at) SELECT md5('r'||n),CASE k WHEN 1 THEN 'tag' ELSE 'post' END,lpad(n::text,52,'y'),CASE k WHEN 1 THEN 't' END,'/pub/app/r/'||k,now()-n*interval '1 second' FROM generate_series(1001,20000) n,generate_series(1,2) k",
            "INSERT INTO reference(resource_id,kind,author,label,object_path,created_at) SELECT md5('a'||n),'tag',lpad(n::text,52,'y'),'t','/pub/app/a/'||k,now()-n*interval '1 second' FROM generate_series(501,5000) n,generate_series(1,4) k",
            "INSERT INTO resource_derivation(parent_id,child_id,adapter,expires_at) SELECT md5('r20000'),md5('r'||n),'test',now()-interval '1 hour' FROM generate_series(1,2000) n",
            "RESET session_replication_role",
        ] {
            sqlx::query(statement).execute(&mut *seed).await.unwrap();
        }
        drop(seed);
        sqlx::query("VACUUM ANALYZE").execute(&pool).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL work_mem='64kB'")
            .execute(&mut *tx)
            .await
            .unwrap();
        let gauge: serde_json::Value = sqlx::query_scalar(&format!(
            "EXPLAIN (FORMAT JSON) {}",
            *crate::telemetry::QUEUE_DEPTH
        ))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let claim: serde_json::Value =
            sqlx::query_scalar(&format!("EXPLAIN (FORMAT JSON) {}", *CLAIM))
                .bind(vec!["web"])
                .bind(60.0)
                .bind(10_i64)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        // The claim reads each route's due rows in claim order from its index: no sort of every
        // due row of the routes.
        fn index_scans(plan: &serde_json::Value, found: &mut Vec<String>) {
            if let Some(index) = plan["Index Name"].as_str() {
                found.push(format!(
                    "{} {index}",
                    plan["Node Type"].as_str().unwrap_or_default()
                ));
            }
            for child in plan["Plans"].as_array().into_iter().flatten() {
                index_scans(child, found);
            }
        }
        let mut indexes = vec![];
        index_scans(&claim[0]["Plan"], &mut indexes);
        assert!(
            indexes
                .iter()
                .any(|i| i == "Index Scan resource_claim_order_idx"),
            "{indexes:?}: {claim}"
        );
        for (name, plan) in [("gauge", gauge), ("claim", claim)] {
            let mut scans = vec![];
            reference_scans(&plan[0]["Plan"], &mut scans);
            // The row's own references and its aliases'.
            assert_eq!(scans.len(), 2, "{name}: {plan}");
            for (node, condition) in &scans {
                assert!(
                    node != "Seq Scan" && condition.contains("resource_id"),
                    "{name}: {node} {condition}: {plan}"
                );
            }
        }
        drop(tx);
        // The probes' answer is the view's (read in one pass, with the memory for it): every
        // link but the 500 nothing keeps.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL work_mem='64MB'")
            .execute(&mut *tx)
            .await
            .unwrap();
        let pending: (i64, i64) = sqlx::query_as(&format!(
            "SELECT count(*) FILTER(WHERE {CLAIMABLE}),count(*) FILTER(WHERE {}) FROM resource",
            CLAIMABLE.replace(REFERENCED, VIEWED)
        ))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(pending, (24_500, 24_500));
    }

    /// A batch whose first link's author is over budget runs nothing: the first link waits the
    /// author's turn, every other link of the batch is put back (no lease, its claim's
    /// generation, due in a second), and none is charged. The refusal put no other link off, so
    /// the worker keeps its pacing slot.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_refused_batch_is_put_back_whole(pool: PgPool) {
        let slot = Instant::now() + Duration::from_secs(3600);
        let mut worker = worker(&pool, slot);
        // One link in a hundred seconds for the author, spent just now.
        worker.cfg.author_requests_per_second = 0.01;
        let rate = worker.cfg.author_requests_per_second;
        let spent = claimed(&pool, "https://refused-batch.example.org/spent").await;
        assert!(worker.authors.admit(&pool, &spent, rate).await.unwrap());
        let batch = [
            claimed(&pool, "https://refused-batch.example.org/first").await,
            claimed(&pool, "https://refused-batch.example.org/second").await,
        ];
        worker.finish(&batch, slot).await;
        let ids: Vec<&str> = batch.iter().map(|j| j.id.as_str()).collect();
        let waits: Vec<f64> = sqlx::query_scalar(
            "SELECT extract(epoch FROM next_attempt_at-now())::float8 FROM resource WHERE id=ANY($1) ORDER BY array_position($1,id)",
        )
        .bind(&ids)
        .fetch_all(&pool)
        .await
        .unwrap();
        for job in &batch {
            assert_eq!(
                lease(&pool, &job.id).await,
                (false, job.generation),
                "{}",
                job.uri
            );
            assert_eq!(
                row(&pool, &job.id).await,
                ("pending".into(), 0, 0, false, None),
                "{}: not run, nothing charged",
                job.uri
            );
        }
        assert!(
            (90.0..=100.5).contains(&waits[0]),
            "the author's turn: {waits:?}"
        );
        assert!((0.0..=1.0).contains(&waits[1]), "put back: {waits:?}");
        assert_eq!(*worker.rate.lock().await, slot, "the slot is kept");
    }

    /// The put-back is fenced by the claim's generation: a link of the batch whose lease ran out
    /// and that another worker claimed since keeps that worker's lease.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_put_back_leaves_a_link_claimed_again_alone(pool: PgPool) {
        let slot = Instant::now() + Duration::from_secs(3600);
        let mut worker = worker(&pool, slot);
        worker.cfg.author_requests_per_second = 0.01;
        let rate = worker.cfg.author_requests_per_second;
        let spent = claimed(&pool, "https://refused-batch.example.org/spent").await;
        assert!(worker.authors.admit(&pool, &spent, rate).await.unwrap());
        let first = claimed(&pool, "https://refused-batch.example.org/first").await;
        let second = claimed(&pool, "https://refused-batch.example.org/second").await;
        sqlx::query("UPDATE resource SET lease_until=now()-interval '1 second' WHERE id=$1")
            .bind(&second.id)
            .execute(&pool)
            .await
            .unwrap();
        let again = claim(&pool, "web", &QueueConfig::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (again.id.as_str(), again.generation),
            (second.id.as_str(), second.generation + 1)
        );
        worker.finish(&[first.clone(), second.clone()], slot).await;
        assert_eq!(lease(&pool, &first.id).await, (false, first.generation));
        assert_eq!(
            lease(&pool, &second.id).await,
            (true, again.generation),
            "the new claim keeps its lease"
        );
    }

    /// A claim's lease is sized from the deadline its batch runs under (`RESOLVE_TIMEOUT` a
    /// link), not from a number of its own: at every batch size the lease ends
    /// `LEASE_MARGIN_SECS` after the deadline, and a claim whose batch ends sooner than
    /// `lease_secs` is leased `lease_secs`.
    #[test]
    fn a_lease_is_its_batchs_deadline_and_a_margin() {
        let cfg = QueueConfig::default();
        assert_eq!((cfg.lease_secs, LEASE_MARGIN_SECS), (60, 10));
        for size in 1..=50usize {
            let deadline = RESOLVE_TIMEOUT.as_secs() * size as u64;
            assert_eq!(
                batch_deadline(size),
                Duration::from_secs(deadline),
                "{size}"
            );
            assert_eq!(
                lease_secs(&cfg, size),
                (deadline + LEASE_MARGIN_SECS).max(cfg.lease_secs),
                "{size}"
            );
        }
        // At today's constant: a link alone, three (the last batch `lease_secs` covers), four
        // (the first it does not) and fifty.
        assert_eq!(RESOLVE_TIMEOUT, Duration::from_secs(15));
        assert_eq!(
            [1, 3, 4, 50].map(|size| lease_secs(&cfg, size)),
            [60, 60, 70, 760]
        );
        // An operator's longer lease stays.
        let long = QueueConfig {
            lease_secs: 900,
            ..QueueConfig::default()
        };
        assert_eq!(lease_secs(&long, 50), 900);
    }

    /// One link read alone (`resolve`: a job run alone, a 304's re-read) is cut off at
    /// `RESOLVE_TIMEOUT`: a timeout, to be read again in a minute, whatever the resolver was
    /// doing. A read that ends just inside it is its answer.
    #[tokio::test(start_paused = true)]
    async fn a_read_past_the_resolve_timeout_is_a_timeout() {
        let uri = "https://slow.example.org/page";
        let started = Instant::now();
        let error = resolve(&After(Duration::from_secs(3600)), uri, false)
            .await
            .expect_err("cut off");
        let took = started.elapsed();
        assert!(
            took >= RESOLVE_TIMEOUT && took < RESOLVE_TIMEOUT + Duration::from_secs(1),
            "{took:?}"
        );
        let retry = error
            .downcast_ref::<crate::resolver::RetryLater>()
            .expect("a wait");
        assert_eq!((retry.class, retry.seconds), ("timeout", 60));
        assert_eq!(crate::resolver::error_class(&error), "timeout");
        let doc = resolve(
            &After(RESOLVE_TIMEOUT - Duration::from_millis(1)),
            uri,
            false,
        )
        .await
        .unwrap();
        assert_eq!(doc.name.as_deref(), Some("A page"));
    }

    /// The same read through the finish: the job waits as a timeout (the first in a row charges
    /// no attempt). Only the read runs on the paused clock: no statement is in flight then.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_job_read_past_the_resolve_timeout_waits_as_a_timeout(pool: PgPool) {
        let cfg = QueueConfig::default();
        let job = claimed(&pool, "https://slow.example.org/alone").await;
        let slow = After(Duration::from_secs(3600));
        tokio::time::pause();
        let result = resolve(&slow, &job.uri, false).await;
        tokio::time::resume();
        guarded_finish_job(&pool, &slow, &cfg, &Default::default(), &job, result)
            .await
            .unwrap();
        assert_eq!(
            row(&pool, &job.id).await,
            ("pending".into(), 0, 1, false, Some("timeout".into()))
        );
    }

    /// A keyless event platform's card (its manifest's mode `none`) is read again after the
    /// platform's cadence floor; a platform with a mode of its own follows the refresh tiers
    /// (an undated card: the first, a week).
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_keyless_platform_s_card_waits_its_cadence_floor(pool: PgPool) {
        struct Platform(crate::adapter::Mode);
        #[async_trait::async_trait]
        impl Resolver for Platform {
            fn name(&self) -> &'static str {
                "event_platform"
            }
            fn matches(&self, _: &str) -> bool {
                true
            }
            fn manifest_for(&self, _: &str) -> crate::adapter::Manifest {
                crate::adapter::Manifest {
                    mode: self.0,
                    cadence_floor: 86400,
                    ..crate::adapter::manifest("event_platform")
                }
            }
            async fn resolve(&self, uri: &str) -> Result<ResourceMeta> {
                let mut doc = ResourceMeta::new(uri, "event_platform", 100);
                doc.name = Some("A platform's page".into());
                Ok(doc)
            }
            fn refresh_after(&self, _: &ResourceMeta) -> Duration {
                Duration::from_secs(100)
            }
        }
        let cfg = QueueConfig::default();
        let week = crate::config::RefreshConfig::default().resource_secs[0] as f64;
        for (n, mode, wait) in [
            (0, crate::adapter::Mode::None, 86400.0),
            (1, crate::adapter::Mode::Resource, week),
        ] {
            let job = claimed(&pool, &format!("https://platform.example.org/{n}")).await;
            run_job(&pool, &Platform(mode), &cfg, &job).await.unwrap();
            let (_, is_final, _, refresh) = schedule(&pool, &job.id).await;
            assert!(!is_final, "{mode:?}");
            assert!(
                refresh.is_some_and(|s| (wait - 60.0..=wait).contains(&s)),
                "{mode:?}: {refresh:?}"
            );
        }
    }

    /// A page answered 304 is a success of its source: its health records no error.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_not_modified_answer_is_a_success_of_its_source(pool: PgPool) {
        /// A page fetched and answered 304.
        struct Unchanged;
        #[async_trait::async_trait]
        impl Resolver for Unchanged {
            fn name(&self) -> &'static str {
                "web"
            }
            fn matches(&self, _: &str) -> bool {
                true
            }
            async fn resolve(&self, _: &str) -> Result<ResourceMeta> {
                let mut fetch = crate::telemetry::FetchGuard::start();
                fetch.status(304);
                drop(fetch);
                Err(crate::resolver::NotModified.into())
            }
            fn refresh_after(&self, _: &ResourceMeta) -> Duration {
                Duration::from_secs(100)
            }
        }
        let cfg = QueueConfig::default();
        let job = claimed(&pool, "https://unchanged.example.org/page").await;
        // An accepted card first, read outside any observed fetch (no health is written).
        run_batch(
            &pool,
            &Page { ended: false },
            &cfg,
            std::slice::from_ref(&job),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE resource SET next_attempt_at=now() WHERE id=$1")
            .bind(&job.id)
            .execute(&pool)
            .await
            .unwrap();
        let job = claim(&pool, "web", &cfg).await.unwrap().unwrap();
        let metrics = crate::telemetry::Metrics::new().unwrap();
        let manifest = Unchanged.manifest_for(&job.uri);
        let run = run_batch(&pool, &Unchanged, &cfg, std::slice::from_ref(&job));
        let (result, _) = crate::telemetry::observe(&metrics, &manifest, run).await;
        result.unwrap();
        let health: (Option<String>, i32, bool) = sqlx::query_as(
            "SELECT last_error,consecutive_failures,last_success_at IS NOT NULL FROM source_state WHERE source=$1",
        )
        .bind(&manifest.source)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(health, (None, 0, true));
    }

    /// With a long expedited backlog of one over-budget author, another author's plain due link
    /// is claimed within a few slots and claims do not spin over the backlog.
    #[sqlx::test(migrations = "../../migrations")]
    async fn an_over_budget_author_s_expedited_backlog_does_not_hold_up_another_author_s_due_link(
        pool: PgPool,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Counting(AtomicUsize);
        #[async_trait::async_trait]
        impl Resolver for Counting {
            fn name(&self) -> &'static str {
                "web"
            }
            fn matches(&self, _: &str) -> bool {
                true
            }
            async fn resolve(&self, uri: &str) -> Result<ResourceMeta> {
                self.0.fetch_add(1, Ordering::Relaxed);
                let mut doc = ResourceMeta::new(uri, "web", 100);
                doc.name = Some("A page".into());
                Ok(doc)
            }
            fn refresh_after(&self, _: &ResourceMeta) -> Duration {
                Duration::from_secs(100)
            }
        }
        let backlog = 120_usize;
        let flood_author = "a".repeat(52);
        let other_author = "b".repeat(52);
        for statement in [
            "INSERT INTO resource(id,uri,resolver,next_attempt_at,priority_at) \
               SELECT md5('f'||n),'https://flood.example.org/'||lpad(n::text,3,'0'),'web', \
                 now()-interval '1 minute',now()-(120-n)*interval '1 millisecond' \
               FROM generate_series(0,119) n",
            "INSERT INTO reference(resource_id,kind,author,label,object_path,created_at,unit_key) \
               SELECT id,'tag',$1,'t','/pub/t/'||id,now(),'tag:t' FROM resource",
        ] {
            if statement.contains("$1") {
                sqlx::query(statement)
                    .bind(&flood_author)
                    .execute(&pool)
                    .await
                    .unwrap();
            } else {
                sqlx::query(statement).execute(&pool).await.unwrap();
            }
        }
        let other_uri = "https://other.example.org/plain";
        let other_id = crate::store::ensure_resource(&pool, other_uri)
            .await
            .unwrap();
        sqlx::query("UPDATE resource SET orphaned_at=NULL,next_attempt_at=now()-interval '1 second' WHERE id=$1")
            .bind(&other_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO reference(resource_id,kind,author,label,object_path,created_at,unit_key) VALUES($1,'tag',$2,'t','/pub/t/'||$1,now(),'tag:t')")
            .bind(&other_id)
            .bind(&other_author)
            .execute(&pool)
            .await
            .unwrap();

        let resolver = Arc::new(Counting(AtomicUsize::new(0)));
        let cfg = QueueConfig {
            author_requests_per_second: 0.05,
            ..QueueConfig::default()
        };
        let canary = crate::config::CanaryConfig {
            enabled: false,
            ..Default::default()
        };
        let authors = Arc::new(AuthorBudget::default());
        let metrics = Arc::new(crate::telemetry::Metrics::new().unwrap());
        let wake = Arc::new(Notify::new());
        let rate = Arc::new(Mutex::new(Instant::now()));
        let (stop, shutdown) = watch::channel(false);
        let mut workers = JoinSet::new();
        for _ in 0..2 {
            workers.spawn(
                Worker {
                    pool: pool.clone(),
                    resolver: resolver.clone(),
                    requests_per_second: 50.0,
                    cfg: cfg.clone(),
                    refresh: Default::default(),
                    canary: canary.clone(),
                    authors: authors.clone(),
                    metrics: metrics.clone(),
                    wake: wake.clone(),
                    rate: rate.clone(),
                }
                .run(shutdown.clone()),
            );
        }

        let started = Instant::now();
        loop {
            let status: String = sqlx::query_scalar("SELECT status FROM resource WHERE id=$1")
                .bind(&other_id)
                .fetch_one(&pool)
                .await
                .unwrap();
            if status == "ok" {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "other author's plain link stayed waiting"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let elapsed_ms = started.elapsed().as_millis();
        let _ = stop.send(true);
        while workers.join_next().await.is_some() {}

        let claims: i64 =
            sqlx::query_scalar("SELECT coalesce(sum(generation),0)::bigint FROM resource")
                .fetch_one(&pool)
                .await
                .unwrap();
        let resolved = resolver.0.load(Ordering::Relaxed);
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM resource WHERE uri LIKE 'https://flood.example.org/%' \
             AND status='pending' AND priority_at IS NOT NULL AND next_attempt_at>now()",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            claims <= 5,
            "too many claims ({claims}) before other author's link resolved (resolved={resolved}, waiting={waiting}/{backlog}, elapsed_ms={elapsed_ms})"
        );
        assert_eq!(resolved, 2, "claims={claims} waiting={waiting}");
        assert_eq!(waiting as usize, backlog - 1);
    }
}
