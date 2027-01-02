//! The catalogue tables: the batch writer, the removal of rows a full import did not read, the
//! drop, and the state rows.
//!
//! Every write is bounded: at most [`BATCH_ROWS`] cards per transaction, and the sweeps read
//! [`SWEEP_ROWS`] rows of the catalogue per transaction, in `source_id` order over the
//! `(catalogue, source_id)` index. The state row's `cards` moves with each transaction that adds
//! or removes cards, so it is never counted over the table.
use super::{Card, Catalogue, CataloguesConfig, Reject, Row};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use std::{
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

/// The most cards one transaction writes or removes. Fixed: a transaction of this size takes
/// milliseconds and a few hundred kilobytes, and no deployment needs another.
pub const BATCH_ROWS: usize = 1000;
/// The rows of one catalogue a sweep (the removal after a full import, the drop) reads per
/// transaction.
pub const SWEEP_ROWS: i64 = 10_000;

/// A transaction that reads cards through the index of their `keys` (or of their links), never
/// across the table: Postgres has no statistics on a key only one card holds, takes it for one of
/// thousands and would rather read every card. A statement here reads the keys in a subquery with
/// `OFFSET 0` and filters by catalogue outside it: filtered beside the keys, the planner may add
/// every card of the catalogue to the read.
pub(crate) async fn key_reads(pool: &PgPool) -> Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('max_parallel_workers_per_gather','0',true),set_config('enable_indexscan','off',true),set_config('enable_seqscan','off',true)")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// What a write did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WriteReport {
    /// New cards.
    pub inserted: u64,
    /// Cards whose content hash changed: rewritten.
    pub changed: u64,
    /// Cards whose content hash is the stored one: only stamped with the generation when a full
    /// import reads them, never rewritten.
    pub unchanged: u64,
    /// Cards [`Card::checked`] refused.
    pub rejected: u64,
    /// Cards removed (`remove`, and the rows a full import did not read).
    pub removed: u64,
}
impl std::ops::AddAssign for WriteReport {
    fn add_assign(&mut self, o: Self) {
        self.inserted += o.inserted;
        self.changed += o.changed;
        self.unchanged += o.unchanged;
        self.rejected += o.rejected;
        self.removed += o.removed;
    }
}

/// A catalogue's state row (`catalogue_state`).
#[derive(Clone, Debug, PartialEq, Serialize, sqlx::FromRow)]
pub struct State {
    pub catalogue: String,
    /// `idle`, `import` (a full import, the first or a re-import), `update`, `failed` or
    /// `disabled`.
    pub phase: String,
    /// The run `cursor` belongs to (`import`, `update`); none when no run is under way.
    pub run: Option<String>,
    /// The generation of the last full import begun.
    pub generation: i64,
    /// Where the run under way resumes, as its importer wrote it.
    pub cursor: Option<serde_json::Value>,
    /// Where the next update starts (a replication sequence, a time), as the last finished run
    /// left it; kept from run to run.
    pub position: Option<serde_json::Value>,
    pub cards: i64,
    pub upstream_version: Option<String>,
    pub last_import_at: Option<DateTime<Utc>>,
    pub last_update_at: Option<DateTime<Utc>>,
    /// The scope of the last finished full import (`CataloguesConfig::scope`): a full import of a
    /// narrower scope may remove more cards than `run::SHRINK_FLOOR` lets one of the same scope.
    pub scope: Option<serde_json::Value>,
    /// The cards the full import of `generation` has read so far (written, changed or stamped):
    /// what `run::SHRINK_FLOOR` compares with `cards`.
    pub generation_cards: i64,
    /// The operator let the next full import remove the cards it did not read, whatever their
    /// share (`pinakesd catalogue allow-shrink`); cleared when that import ends.
    pub shrink_allowed: bool,
    /// Why an update asked for a full import (its importer's fixed words), until that import
    /// begins; none when none is asked for.
    pub import_requested: Option<String>,
    /// How current the cards are: the upstream time of the data the last finished run left (a
    /// dump's date, the time of the last change applied). The update lag counts from it.
    pub upstream_at: Option<DateTime<Utc>>,
    /// Why the importer waits (free disk, another large import, its lock), while it does.
    pub waiting: Option<String>,
    /// The last failure, kept after a later success; `error_count` counts them all.
    pub last_error: Option<String>,
    pub error_count: i64,
    pub updated_at: DateTime<Utc>,
}
impl State {
    /// When the catalogue was last current: its last finished full import or update.
    pub fn current_at(&self) -> Option<DateTime<Utc>> {
        self.last_import_at.max(self.last_update_at)
    }
}

/// `position` without its `waiting_since` key: none when the key was all it held.
///
/// Under `waiting_since` an importer's task keeps when it began waiting and why
/// (`{"reason": "disk", "at": <time>}`), so `pinakes_catalogue_waiting_seconds` counts a wait
/// across daemon restarts (`run::run`). Only the task writes it, and it goes when the wait ends:
/// when a run starts (`run::step`), when a step finds nothing due, and when the catalogue is off
/// at a start. A [`State`] never holds it: importers never see it.
pub(crate) const POSITION_WITHOUT_WAIT: &str = "CASE WHEN position ? 'waiting_since' THEN nullif(position-'waiting_since','{}'::jsonb) ELSE position END";
/// A state row's columns as a [`State`] reads them.
fn state_columns() -> String {
    format!("catalogue,phase,run,generation,cursor,{POSITION_WITHOUT_WAIT} AS position,cards,upstream_version,last_import_at,last_update_at,upstream_at,import_requested,waiting,last_error,error_count,updated_at,scope,generation_cards,shrink_allowed")
}
/// The state row of `catalogue`, made when it has none: one statement, so a drop that deletes
/// the row at the same time can't leave it missing between a write and a read.
pub async fn ensure_state(pool: &PgPool, catalogue: Catalogue) -> Result<State> {
    Ok(sqlx::query_as(&format!(
        "INSERT INTO catalogue_state(catalogue) VALUES($1) ON CONFLICT (catalogue) DO UPDATE SET catalogue=excluded.catalogue RETURNING {}",
        state_columns()
    ))
    .bind(catalogue.name())
    .fetch_one(pool)
    .await?)
}
pub async fn state(pool: &PgPool, catalogue: Catalogue) -> Result<Option<State>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {} FROM catalogue_state WHERE catalogue=$1",
        state_columns()
    ))
    .bind(catalogue.name())
    .fetch_optional(pool)
    .await?)
}
/// Every state row, by catalogue name.
pub async fn states(pool: &PgPool) -> Result<Vec<State>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {} FROM catalogue_state ORDER BY catalogue",
        state_columns()
    ))
    .fetch_all(pool)
    .await?)
}
/// The `phase` of each catalogue's state row as the configuration the daemon starts with says:
/// `disabled` for a catalogue that is off, and `idle` again for one turned back on. The run under
/// way and its cursor stay, so a catalogue turned back on resumes. Rows only: a catalogue that
/// never ran has none, and gets none here.
pub async fn sync_switches(pool: &PgPool, config: &CataloguesConfig) -> Result<()> {
    let on = config.enabled_names();
    sqlx::query("UPDATE catalogue_state SET phase='disabled',waiting=NULL,updated_at=now() WHERE NOT catalogue=ANY($1) AND phase<>'disabled'")
        .bind(&on)
        .execute(pool)
        .await?;
    // A catalogue that is off waits for nothing: a wait it was counting ends.
    sqlx::query(&format!("UPDATE catalogue_state SET position={POSITION_WITHOUT_WAIT} WHERE NOT catalogue=ANY($1) AND position ? 'waiting_since'"))
        .bind(&on)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE catalogue_state SET phase='idle',updated_at=now() WHERE catalogue=ANY($1) AND phase='disabled'")
        .bind(&on)
        .execute(pool)
        .await?;
    Ok(())
}

/// The refused cards one process names at info in an hour, all catalogues together; the others are
/// named at debug, so a dump whose format changed does not fill the log.
const NAMED_PER_HOUR: u32 = 100;
/// Whether one more refused card is named at info at `now`; `named` is the hour under way (its
/// start, and how many it named).
fn names_one_more(named: &mut Option<(Instant, u32)>, now: Instant) -> bool {
    let (_, n) = match named {
        Some(hour) if now.duration_since(hour.0) < Duration::from_secs(3600) => hour,
        _ => named.insert((now, 0)),
    };
    *n = n.saturating_add(1);
    *n <= NAMED_PER_HOUR
}
/// Log a card that is not stored: by its own checks (`reject`), or by the table's.
pub(super) fn log_rejected(catalogue: Catalogue, source_id: &str, reject: Option<Reject>) {
    static NAMED: Mutex<Option<(Instant, u32)>> = Mutex::new(None);
    let info = names_one_more(
        &mut NAMED.lock().unwrap_or_else(PoisonError::into_inner),
        Instant::now(),
    );
    // Its ID as far as a valid one goes: an over-long ID is one reason to refuse.
    let mut shown: String = source_id.chars().take(128).collect();
    shown.retain(|c| !c.is_control());
    let catalogue = catalogue.name();
    let reason = reject.map_or_else(|| "table".to_owned(), |r| format!("{r:?}"));
    if info {
        tracing::info!(catalogue, source_id = %shown, reason, "catalogue card rejected");
    } else {
        tracing::debug!(catalogue, source_id = %shown, reason, "catalogue card rejected");
    }
}

/// The cards checked ([`Card::checked`]), each `source_id` once (the last one given wins), with
/// the number refused.
fn rows(catalogue: Catalogue, cards: &[Card]) -> (Vec<Row>, u64) {
    let mut rejected = 0;
    let mut rows: Vec<Row> = Vec::with_capacity(cards.len());
    let mut at = std::collections::HashMap::new();
    for card in cards {
        match card.checked(catalogue) {
            Ok(row) => match at.get(&row.source_id) {
                Some(&i) => rows[i] = row,
                None => {
                    at.insert(row.source_id.clone(), rows.len());
                    rows.push(row);
                }
            },
            Err(reject) => {
                rejected += 1;
                log_rejected(catalogue, &card.source_id, Some(reject));
            }
        }
    }
    (rows, rejected)
}

/// Write `cards` of `catalogue`, stamped with `generation`, in transactions of at most
/// [`BATCH_ROWS`]: a new card is inserted, a card whose content hash changed is rewritten, and a
/// card whose hash is the stored one is not rewritten (only its `seen_generation` is raised to
/// `generation` when lower). `cursor`, when given, is saved in the state row with the last part,
/// so a run that stops resumes after the last part it wrote.
pub async fn upsert(
    pool: &PgPool,
    catalogue: Catalogue,
    generation: i64,
    cards: &[Card],
    cursor: Option<&serde_json::Value>,
) -> Result<WriteReport> {
    let (rows, rejected) = rows(catalogue, cards);
    upsert_rows(pool, catalogue, generation, &rows, rejected, cursor).await
}
/// [`upsert`] of rows an importer already checked ([`Card::checked`]), each `source_id` once;
/// `rejected` is the number of cards it refused, for the report.
pub async fn upsert_rows(
    pool: &PgPool,
    catalogue: Catalogue,
    generation: i64,
    rows: &[Row],
    rejected: u64,
    cursor: Option<&serde_json::Value>,
) -> Result<WriteReport> {
    write_rows(pool, catalogue, generation, rows, rejected, cursor, true).await
}
/// [`upsert`] of cards a full import already read in this generation, written again with more
/// of their data (Wikidata's labels read after the cards): they don't count again toward the
/// cards the generation read (`generation_cards`, which the shrink floor compares).
pub async fn rewrite(
    pool: &PgPool,
    catalogue: Catalogue,
    generation: i64,
    cards: &[Card],
    cursor: Option<&serde_json::Value>,
) -> Result<WriteReport> {
    let (rows, rejected) = rows(catalogue, cards);
    write_rows(pool, catalogue, generation, &rows, rejected, cursor, false).await
}
async fn write_rows(
    pool: &PgPool,
    catalogue: Catalogue,
    generation: i64,
    rows: &[Row],
    rejected: u64,
    cursor: Option<&serde_json::Value>,
    read: bool,
) -> Result<WriteReport> {
    ensure_state(pool, catalogue).await?;
    let mut report = WriteReport {
        rejected,
        ..WriteReport::default()
    };
    crate::telemetry::catalogue_cards(
        catalogue.name(),
        WriteReport {
            rejected,
            ..WriteReport::default()
        },
    );
    let parts = rows.chunks(BATCH_ROWS).count();
    if parts == 0 {
        if let Some(cursor) = cursor {
            save_cursor(pool, catalogue, cursor).await?;
        }
        return Ok(report);
    }
    for (n, part) in rows.chunks(BATCH_ROWS).enumerate() {
        let mut tx = pool.begin().await?;
        let written = write_part_counted(&mut tx, catalogue, generation, part, read).await?;
        report += written;
        if n + 1 == parts {
            if let Some(cursor) = cursor {
                sqlx::query(
                    "UPDATE catalogue_state SET cursor=$2,updated_at=now() WHERE catalogue=$1",
                )
                .bind(catalogue.name())
                .bind(cursor)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        crate::telemetry::catalogue_cards(catalogue.name(), written);
    }
    Ok(report)
}
async fn save_cursor(
    pool: &PgPool,
    catalogue: Catalogue,
    cursor: &serde_json::Value,
) -> Result<()> {
    sqlx::query("UPDATE catalogue_state SET cursor=$2,updated_at=now() WHERE catalogue=$1")
        .bind(catalogue.name())
        .bind(cursor)
        .execute(pool)
        .await?;
    Ok(())
}
/// One part: the upsert that writes only changed content, then the stamp of the unchanged rows,
/// then the state row's count.
#[cfg(test)]
async fn write_part(
    tx: &mut Transaction<'_, Postgres>,
    catalogue: Catalogue,
    generation: i64,
    part: &[Row],
) -> Result<WriteReport> {
    write_part_counted(tx, catalogue, generation, part, true).await
}
/// [`write_part`]; `read` false for a rewrite of cards the generation has read already (they
/// don't count again toward `generation_cards`, which the shrink floor compares).
async fn write_part_counted(
    tx: &mut Transaction<'_, Postgres>,
    catalogue: Catalogue,
    generation: i64,
    part: &[Row],
    read: bool,
) -> Result<WriteReport> {
    let input: Vec<serde_json::Value> = part
        .iter()
        .map(|r| {
            serde_json::json!({
                "source": r.source, "source_id": r.source_id, "uri": r.uri, "type": r.r#type,
                "name": r.name, "other_names": r.other_names, "description": r.description,
                "labels": r.labels, "keys": r.keys, "related_uris": r.related_uris,
                "lon": r.lon, "lat": r.lat, "fame": r.fame, "details": r.details, "ids": r.ids,
                "content_hash": hex(&r.content_hash),
            })
        })
        .collect();
    // `fit` keeps the rows the table's checks take, as PostgreSQL measures them (the caps of its
    // texts and lists by the table's own `catalogue_card_fits`): `Card::checked` already holds a
    // card to them, and a row it misjudged is refused here alone, never with its whole part
    // (which would stop the run at the same part on every retry).
    let (inserted, changed, refused): (i64, i64, Vec<String>) = sqlx::query_as(
        "WITH input AS (SELECT * FROM jsonb_to_recordset($3::jsonb) AS x(source text,source_id text,uri text,type text,name text,other_names text[],description text,labels text[],keys text[],related_uris text[],lon float8,lat float8,fame real,details jsonb,ids jsonb,content_hash text)),\
         fit AS (SELECT * FROM input WHERE octet_length(uri) BETWEEN 1 AND 2048 AND octet_length(source_id) BETWEEN 1 AND 512 AND jsonb_typeof(details)='object' AND octet_length(details::text)<=8192 AND jsonb_typeof(ids)='object' AND octet_length(ids::text)<=65536 AND catalogue_card_fits(type,name,other_names,description,labels,keys,related_uris)),\
         written AS (INSERT INTO catalogue_card AS c(catalogue,source,source_id,uri,type,name,other_names,description,labels,keys,related_uris,point,fame,details,ids,content_hash,seen_generation) \
          SELECT $1,source,source_id,uri,type,name,other_names,description,labels,keys,related_uris,\
           CASE WHEN lon IS NULL OR lat IS NULL THEN NULL ELSE ST_SetSRID(ST_MakePoint(lon,lat),4326) END,fame,details,ids,decode(content_hash,'hex'),$2 FROM fit \
          ON CONFLICT (catalogue,source_id) DO UPDATE SET source=excluded.source,uri=excluded.uri,type=excluded.type,name=excluded.name,other_names=excluded.other_names,\
           description=excluded.description,labels=excluded.labels,keys=excluded.keys,related_uris=excluded.related_uris,point=excluded.point,fame=excluded.fame,\
           details=excluded.details,ids=excluded.ids,content_hash=excluded.content_hash,seen_generation=greatest(c.seen_generation,excluded.seen_generation),updated_at=now() \
          WHERE c.content_hash<>excluded.content_hash \
          RETURNING (c.xmax::text='0') AS inserted) \
         SELECT count(*) FILTER (WHERE inserted),count(*) FILTER (WHERE NOT inserted),\
          array(SELECT source_id FROM input EXCEPT SELECT source_id FROM fit) FROM written",
    )
    .bind(catalogue.name())
    .bind(generation)
    .bind(serde_json::Value::Array(input))
    .fetch_one(&mut **tx)
    .await?;
    for id in &refused {
        log_rejected(catalogue, id, None);
    }
    let ids: Vec<&str> = part
        .iter()
        .map(|r| r.source_id.as_str())
        .filter(|id| !refused.iter().any(|r| r == id))
        .collect();
    let stamped = sqlx::query("UPDATE catalogue_card SET seen_generation=$2 WHERE catalogue=$1 AND source_id=ANY($3) AND seen_generation<$2")
        .bind(catalogue.name())
        .bind(generation)
        .bind(&ids)
        .execute(&mut **tx)
        .await?
        .rows_affected() as i64;
    // The cards this generation has read: new ones, changed ones and stamped ones (a resumed run
    // writing a part again counts its changed cards twice, never its unchanged ones). A rewrite
    // of cards already read counts only a card it adds.
    sqlx::query("UPDATE catalogue_state SET cards=cards+$2,generation_cards=generation_cards+$3,updated_at=now() WHERE catalogue=$1")
        .bind(catalogue.name())
        .bind(inserted)
        .bind(if read { inserted + changed + stamped } else { inserted })
        .execute(&mut **tx)
        .await?;
    Ok(WriteReport {
        inserted: inserted as u64,
        changed: changed as u64,
        unchanged: (ids.len() as i64 - inserted - changed) as u64,
        rejected: refused.len() as u64,
        ..WriteReport::default()
    })
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Remove the cards of `catalogue` with these source IDs (items an update found removed
/// upstream), in transactions of at most [`BATCH_ROWS`]; `cursor`, when given, is saved with the
/// last one. The number removed.
pub async fn remove(
    pool: &PgPool,
    catalogue: Catalogue,
    source_ids: &[String],
    cursor: Option<&serde_json::Value>,
) -> Result<u64> {
    ensure_state(pool, catalogue).await?;
    let mut removed = 0;
    let parts = source_ids.chunks(BATCH_ROWS).count();
    for (n, part) in source_ids.chunks(BATCH_ROWS).enumerate() {
        let mut tx = pool.begin().await?;
        let gone =
            sqlx::query("DELETE FROM catalogue_card WHERE catalogue=$1 AND source_id=ANY($2)")
                .bind(catalogue.name())
                .bind(part)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        // One that is down is not put back when it is lifted.
        sqlx::query(
            "UPDATE suppressed_card SET upstream=false WHERE catalogue=$1 AND source_id=ANY($2)",
        )
        .bind(catalogue.name())
        .bind(part)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE catalogue_state SET cards=greatest(cards-$2,0),cursor=coalesce($3,cursor),updated_at=now() WHERE catalogue=$1")
            .bind(catalogue.name())
            .bind(gone as i64)
            .bind(cursor.filter(|_| n + 1 == parts))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        crate::telemetry::catalogue_cards(
            catalogue.name(),
            WriteReport {
                removed: gone,
                ..WriteReport::default()
            },
        );
        removed += gone;
    }
    if parts == 0 {
        if let Some(cursor) = cursor {
            save_cursor(pool, catalogue, cursor).await?;
        }
    }
    Ok(removed)
}

/// Let the next full import of `catalogue` remove the cards it does not read, whatever their share
/// of the catalogue (`pinakesd catalogue allow-shrink`), while the full import under way last
/// failed as `shrunk`: it then goes through at its next try, unless a run fails for another
/// reason first (`run::record_failure` takes the allowance back). Refused in any other state.
pub async fn allow_shrink(pool: &PgPool, catalogue: Catalogue) -> Result<Allowance> {
    let state: Option<bool> = sqlx::query_scalar(
        "UPDATE catalogue_state SET shrink_allowed=shrink_allowed OR coalesce(run='import' AND phase='failed' AND (last_error='shrunk' OR last_error LIKE 'shrunk (%'),false),updated_at=now() WHERE catalogue=$1 RETURNING shrink_allowed",
    )
    .bind(catalogue.name())
    .fetch_optional(pool)
    .await?;
    Ok(match state {
        Some(true) => Allowance::Allowed,
        Some(false) => Allowance::NotShrunk,
        None => Allowance::NoState,
    })
}
/// Clear the refusal `catalogue`'s position holds (`run::REFUSED`, `pinakesd catalogue
/// clear-refusal`): its importer reads the refused version again at its next run, an update as
/// any. Needs no lock (a run under way that refuses again sets it again). What was refused, if
/// anything.
pub async fn clear_refusal(
    pool: &PgPool,
    catalogue: Catalogue,
) -> Result<Option<serde_json::Value>> {
    let mut tx = pool.begin().await?;
    let refused: Option<Option<serde_json::Value>> = sqlx::query_scalar(
        "SELECT position->'refused' FROM catalogue_state WHERE catalogue=$1 FOR UPDATE",
    )
    .bind(catalogue.name())
    .fetch_optional(&mut *tx)
    .await?;
    let refused = refused.flatten().filter(|v| !v.is_null());
    if refused.is_some() {
        sqlx::query("UPDATE catalogue_state SET position=position-$2::text[],updated_at=now() WHERE catalogue=$1")
            .bind(catalogue.name())
            .bind(&super::run::REFUSAL_KEYS[..])
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(refused)
}
/// What [`allow_shrink`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Allowance {
    /// The next try of the run that failed as shrunk removes what it does not read.
    Allowed,
    /// No full import under way last failed as shrunk: nothing is allowed.
    NotShrunk,
    /// The catalogue has no state row: it never ran.
    NoState,
}
/// The stored cards of `catalogue` with these source IDs, as cards again (an importer that
/// rewrites part of a stored card, such as its labels, reads it back with this). At most
/// [`BATCH_ROWS`] per call; IDs with no card are left out.
pub async fn cards(
    pool: &PgPool,
    catalogue: Catalogue,
    source_ids: &[String],
) -> Result<Vec<Card>> {
    anyhow::ensure!(
        source_ids.len() <= BATCH_ROWS,
        "at most {BATCH_ROWS} cards per read"
    );
    type Stored = (
        String,
        String,
        String,
        String,
        String,
        Vec<String>,
        Option<String>,
        Vec<String>,
        Vec<String>,
        Vec<String>,
        Option<f64>,
        Option<f64>,
        f32,
        serde_json::Value,
        sqlx::types::Json<super::Ids>,
    );
    let rows: Vec<Stored> = sqlx::query_as(
        "SELECT source,source_id,uri,type,name,other_names,description,labels,keys,related_uris,ST_X(point),ST_Y(point),fame,details,ids \
         FROM catalogue_card WHERE catalogue=$1 AND source_id=ANY($2) ORDER BY source_id",
    )
    .bind(catalogue.name())
    .bind(source_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| Card {
            source: r.0,
            source_id: r.1,
            uri: r.2,
            r#type: r.3,
            name: r.4,
            other_names: r.5,
            description: r.6,
            labels: r.7,
            keys: r.8,
            related_uris: r.9,
            point: r
                .10
                .zip(r.11)
                .map(|(lon, lat)| crate::model::Point { lat, lon }),
            fame: r.12,
            details: match r.13 {
                serde_json::Value::Object(map) => map,
                _ => serde_json::Map::new(),
            },
            ids: r.14 .0,
        })
        .collect())
}

/// The end of a full import of `generation`: remove the cards of `catalogue` it did not read
/// (`seen_generation` below it), so an item removed upstream leaves with the import that no
/// longer finds it. Reads the catalogue's rows in `source_id` order, [`SWEEP_ROWS`] per
/// transaction. The number removed.
pub async fn finish_import(pool: &PgPool, catalogue: Catalogue, generation: i64) -> Result<u64> {
    // `sweep` tells the total so far: each page's own count is counted.
    let mut counted = 0;
    let removed = sweep(pool, catalogue, Some(generation), |total| {
        crate::telemetry::catalogue_cards(
            catalogue.name(),
            WriteReport {
                removed: total - counted,
                ..WriteReport::default()
            },
        );
        counted = total;
    })
    .await?;
    // One that is down is not put back when it is lifted.
    sqlx::query(
        "UPDATE suppressed_card SET upstream=false WHERE catalogue=$1 AND seen_generation<$2",
    )
    .bind(catalogue.name())
    .bind(generation)
    .execute(pool)
    .await?;
    Ok(removed)
}

/// Delete every card of `catalogue` and its state row (`pinakesd catalogue drop`), in
/// transactions of [`SWEEP_ROWS`] rows; `progress` is told the count after each. The number
/// deleted. The caller holds the catalogue's lock, so no importer writes meanwhile.
pub async fn drop_catalogue(
    pool: &PgPool,
    catalogue: Catalogue,
    progress: impl FnMut(u64),
) -> Result<u64> {
    let dropped = sweep(pool, catalogue, None, progress).await?;
    // Its cards that are down go too; their items stay down (`suppression_address`).
    sqlx::query("DELETE FROM suppressed_card WHERE catalogue=$1")
        .bind(catalogue.name())
        .execute(pool)
        .await?;
    // Its map cells: the sweep's removals leave none, and this deletes any a count that drifted
    // left behind; under the cells' lock, as every cell writer.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(crate::locks::MAP_CELLS)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM catalogue_map_cell WHERE catalogue=$1")
        .bind(catalogue.name())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if catalogue == Catalogue::Osm {
        // What the OSM catalogue's updates recorded goes with it, the aliases its successors
        // made released first (their links answer for themselves again).
        let followed: Vec<String> =
            sqlx::query_scalar("SELECT old_type||'/'||old_id FROM osm_successor")
                .fetch_all(pool)
                .await?;
        super::osm::unfollow(pool, &followed).await?;
        sqlx::query("DELETE FROM osm_successor")
            .execute(pool)
            .await?;
        sqlx::query("DELETE FROM osm_rename").execute(pool).await?;
        sqlx::query("DELETE FROM osm_removed").execute(pool).await?;
    }
    // Tranco's list goes with its cards.
    if catalogue == Catalogue::Tranco {
        sqlx::query("DELETE FROM catalogue_site")
            .execute(pool)
            .await?;
    }
    sqlx::query("DELETE FROM catalogue_state WHERE catalogue=$1")
        .bind(catalogue.name())
        .execute(pool)
        .await?;
    Ok(dropped)
}

/// Walk the catalogue's rows in `source_id` order, a page per transaction, deleting those of the
/// page seen before `generation` (all of them without one).
async fn sweep(
    pool: &PgPool,
    catalogue: Catalogue,
    generation: Option<i64>,
    mut progress: impl FnMut(u64),
) -> Result<u64> {
    let mut after = String::new();
    let mut removed = 0u64;
    loop {
        let mut tx = pool.begin().await?;
        let (last, gone): (Option<String>, i64) = sqlx::query_as(
            "WITH page AS (SELECT source_id FROM catalogue_card WHERE catalogue=$1 AND source_id>$2 ORDER BY source_id LIMIT $3),\
             gone AS (DELETE FROM catalogue_card c USING page p WHERE c.catalogue=$1 AND c.source_id=p.source_id AND ($4::bigint IS NULL OR c.seen_generation<$4) RETURNING 1) \
             SELECT (SELECT max(source_id) FROM page),(SELECT count(*) FROM gone)",
        )
        .bind(catalogue.name())
        .bind(&after)
        .bind(SWEEP_ROWS)
        .bind(generation)
        .fetch_one(&mut *tx)
        .await?;
        if gone > 0 {
            sqlx::query("UPDATE catalogue_state SET cards=greatest(cards-$2,0),updated_at=now() WHERE catalogue=$1")
                .bind(catalogue.name())
                .bind(gone)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        removed += gone as u64;
        progress(removed);
        match last {
            Some(last) => after = last,
            None => return Ok(removed),
        }
    }
}

/// The table's `waiting` cell: a full import an update asked for, with its reason, what its
/// importer refused (`refused` in its position: a version, or each registry's), and why the
/// importer waits.
fn waiting_cell(state: Option<&State>) -> String {
    let position = state.and_then(|s| s.position.as_ref());
    let refused = match position.and_then(|p| p.get(super::run::REFUSED)) {
        // Each version as `run::shown_version` shows it: a digest of an upstream's text.
        Some(serde_json::Value::Object(m)) => Some(format!(
            "refused: {}",
            m.iter()
                .map(|(k, v)| format!("{k} {}", super::run::shown_version(v)))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Some(serde_json::Value::Null) | None => None,
        Some(other) => Some(format!("refused: {}", super::run::shown_version(other))),
    };
    let refused = refused
        // Tranco's homepage reads that wait for a large catalogue's full import (its last run).
        .or_else(|| {
            let p = position?;
            (p.get("next")?.as_str()? == "large_import").then(|| {
                let waits = p
                    .get("waits_for")
                    .and_then(|w| w.as_str())
                    .unwrap_or("a large catalogue");
                format!("homepage reads wait for {waits}'s full import")
            })
        });
    let waiting = state.and_then(|s| s.waiting.as_deref());
    let waiting = match (refused, waiting) {
        (Some(r), Some(w)) if !w.trim().is_empty() => Some(format!("{r}; {w}")),
        (Some(r), _) => Some(r),
        (None, w) => w.map(str::to_owned),
    };
    let waiting = waiting.as_deref();
    match state.and_then(|s| s.import_requested.as_deref()) {
        Some(reason) => {
            let requested = format!("full import requested: {reason}");
            match waiting {
                Some(why) if !why.trim().is_empty() => {
                    one_line(Some(&format!("{requested}; {why}")))
                }
                _ => one_line(Some(&requested)),
            }
        }
        None => one_line(waiting),
    }
}
/// A text on one line of the table: its control characters and line breaks as spaces.
fn one_line(text: Option<&str>) -> String {
    match text {
        Some(text) if !text.trim().is_empty() => text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        _ => "-".into(),
    }
}
/// `pinakesd catalogue status`: one line per catalogue with its switch, phase, cards, the upstream
/// version it read (a dump's date, a list's ID), the last full import and update, how current its
/// cards are, why it waits and its last error.
pub fn status_table(config: &CataloguesConfig, states: &[State]) -> String {
    let at = |t: Option<DateTime<Utc>>| {
        t.map_or("-".to_owned(), |t| {
            t.format("%Y-%m-%d %H:%M:%SZ").to_string()
        })
    };
    let mut lines: Vec<[String; 10]> = vec![[
        "catalogue".to_owned(),
        "enabled".into(),
        "phase".into(),
        "cards".into(),
        "upstream version".into(),
        "last import".into(),
        "last update".into(),
        "current as of".into(),
        "waiting".into(),
        "last error".into(),
    ]];
    for catalogue in Catalogue::ALL {
        let state = states.iter().find(|s| s.catalogue == catalogue.name());
        lines.push([
            catalogue.name().to_owned(),
            if config.enabled(catalogue) {
                "yes"
            } else {
                "no"
            }
            .into(),
            state.map_or("idle", |s| s.phase.as_str()).to_owned(),
            state.map_or(0, |s| s.cards).to_string(),
            one_line(state.and_then(|s| s.upstream_version.as_deref())),
            at(state.and_then(|s| s.last_import_at)),
            at(state.and_then(|s| s.last_update_at)),
            at(state.and_then(|s| s.upstream_at)),
            waiting_cell(state),
            one_line(state.and_then(|s| s.last_error.as_deref())),
        ]);
    }
    let widths: Vec<usize> = (0..10)
        .map(|i| {
            lines
                .iter()
                .map(|l| l[i].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    lines
        .iter()
        .map(|l| {
            l.iter()
                .zip(&widths)
                .map(|(cell, w)| format!("{cell:<w$}"))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The first refused cards of an hour are named at info; a dump whose every card is refused
    /// names no more.
    #[test]
    fn an_hour_names_a_bounded_number_of_refused_cards() {
        let start = Instant::now();
        let mut named = None;
        let shown = (0..5_000)
            .filter(|_| names_one_more(&mut named, start))
            .count();
        assert_eq!(shown, NAMED_PER_HOUR as usize);
        assert!(!names_one_more(
            &mut named,
            start + Duration::from_secs(3599)
        ));
        assert!(names_one_more(
            &mut named,
            start + Duration::from_secs(3600)
        ));
    }
    #[test]
    fn the_status_table_lists_every_catalogue() {
        let mut config = CataloguesConfig::default();
        config.osm.enabled = false;
        let state = State {
            catalogue: "osm".into(),
            phase: "disabled".into(),
            run: None,
            generation: 2,
            cursor: None,
            position: None,
            cards: 1234,
            upstream_version: Some("2026-11-24".into()),
            last_import_at: Some("2026-11-24T10:00:00Z".parse().unwrap()),
            last_update_at: None,
            upstream_at: Some("2026-11-23T00:00:00Z".parse().unwrap()),
            scope: None,
            generation_cards: 0,
            shrink_allowed: false,
            import_requested: None,
            waiting: None,
            last_error: Some("timed\nout".into()),
            error_count: 1,
            updated_at: Utc::now(),
        };
        let table = status_table(&config, &[state]);
        let lines: Vec<_> = table.lines().collect();
        assert_eq!(lines.len(), 10);
        assert!(lines[0].starts_with("catalogue"));
        let osm: Vec<_> = lines[3].split_whitespace().collect();
        assert_eq!(
            osm,
            [
                "osm",
                "no",
                "disabled",
                "1234",
                "2026-11-24",
                "2026-11-24",
                "10:00:00Z",
                "-",
                "2026-11-23",
                "00:00:00Z",
                "-",
                "timed",
                "out"
            ]
        );
        let wikidata: Vec<_> = lines[1].split_whitespace().collect();
        assert_eq!(
            wikidata,
            ["wikidata", "yes", "idle", "0", "-", "-", "-", "-", "-", "-"]
        );
        // A full import an update asked for shows with its reason, and why it waits.
        let mut requested = State {
            catalogue: "wikidata".into(),
            phase: "idle".into(),
            run: None,
            generation: 1,
            cursor: None,
            position: None,
            cards: 5,
            upstream_version: None,
            last_import_at: None,
            last_update_at: None,
            upstream_at: None,
            scope: None,
            generation_cards: 0,
            shrink_allowed: false,
            import_requested: Some("the change stream is gone".into()),
            waiting: Some("osm's full import is under way".into()),
            last_error: None,
            error_count: 0,
            updated_at: Utc::now(),
        };
        let table = status_table(
            &CataloguesConfig::default(),
            std::slice::from_ref(&requested),
        );
        assert!(
            table.lines().nth(1).unwrap().contains(
                "full import requested: the change stream is gone; osm's full import is under way"
            ),
            "{table}"
        );
        requested.waiting = None;
        let table = status_table(&CataloguesConfig::default(), &[requested]);
        assert!(
            table
                .lines()
                .nth(1)
                .unwrap()
                .trim_end()
                .ends_with("full import requested: the change stream is gone  -"),
            "{table}"
        );
    }

    /// A dump the importer refused shows in `waiting` (from its position), before why it waits,
    /// and alone when it does not.
    #[test]
    fn the_status_table_shows_a_refused_dump() {
        let mut refused = State {
            catalogue: "musicbrainz".into(),
            phase: "failed".into(),
            run: None,
            generation: 1,
            cursor: None,
            position: Some(
                serde_json::json!({"version": "20261121-001001", "refused": "20261125-001001"}),
            ),
            cards: 5,
            upstream_version: None,
            last_import_at: None,
            last_update_at: None,
            upstream_at: None,
            import_requested: None,
            waiting: Some("free disk 1.0 GB".into()),
            last_error: Some("refused (8 of 17 cards gone)".into()),
            error_count: 1,
            updated_at: Utc::now(),
            scope: None,
            generation_cards: 0,
            shrink_allowed: false,
        };
        let row = |state: &State| {
            status_table(&CataloguesConfig::default(), std::slice::from_ref(state))
                .lines()
                .nth(2)
                .unwrap()
                .to_owned()
        };
        assert!(
            row(&refused).contains("refused: 20261125-001001; free disk 1.0 GB"),
            "{}",
            row(&refused)
        );
        refused.waiting = None;
        assert!(
            row(&refused).contains("refused: 20261125-001001  refused"),
            "{}",
            row(&refused)
        );
        // The software catalogue's: each registry's file.
        refused.position =
            Some(serde_json::json!({"refused": {"crates.io": "c2", "flathub": "f9"}}));
        assert!(
            row(&refused).contains(&format!(
                "refused: crates.io {}, flathub {}",
                super::super::run::shown_version(&serde_json::json!("c2")),
                super::super::run::shown_version(&serde_json::json!("f9"))
            )),
            "{}",
            row(&refused)
        );
        refused.position = Some(serde_json::json!({"version": "20261121-001001"}));
        assert!(!row(&refused).contains("refused:"), "{}", row(&refused));
    }

    /// A card's identifiers go in with it, read back as they went in, make a change only when
    /// they change (a full import that reads them again writes nothing), and go with the
    /// catalogue's drop.
    #[sqlx::test(migrations = "../../migrations")]
    async fn ids_round_trip_and_unchanged_ones_write_nothing(pool: PgPool) {
        let mut ids = crate::catalogue::Ids::new();
        crate::catalogue::add_id(&mut ids, "P846", "2435099");
        crate::catalogue::add_id(&mut ids, "P214", "113230702");
        crate::catalogue::add_id(&mut ids, "enwiki", "Panthera leo");
        let card = Card {
            source_id: "Q140".into(),
            uri: "https://en.wikipedia.org/wiki/Lion".into(),
            r#type: "Taxon".into(),
            name: "Lion".into(),
            ids: ids.clone(),
            ..Default::default()
        };
        let report = upsert(
            &pool,
            Catalogue::Wikidata,
            1,
            std::slice::from_ref(&card),
            None,
        )
        .await
        .unwrap();
        assert_eq!(report.inserted, 1);
        let back = cards(&pool, Catalogue::Wikidata, &["Q140".to_owned()])
            .await
            .unwrap();
        assert_eq!(back[0].ids, ids);
        let stored: serde_json::Value =
            sqlx::query_scalar("SELECT ids FROM catalogue_card WHERE source_id='Q140'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored["P846"], serde_json::json!(["2435099"]));
        // The card read back is the card written: the same row, the same hash.
        assert_eq!(
            back[0].checked(Catalogue::Wikidata).unwrap(),
            card.checked(Catalogue::Wikidata).unwrap()
        );
        // A full import of the next generation reads it again: only stamped, and an import of
        // the same generation again writes the row not at all.
        let report = upsert(&pool, Catalogue::Wikidata, 2, &back, None)
            .await
            .unwrap();
        assert_eq!(
            (report.inserted, report.changed, report.unchanged),
            (0, 0, 1)
        );
        let xmin = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT xmin::text||'/'||seen_generation FROM catalogue_card WHERE source_id='Q140'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let stamped = xmin().await;
        assert!(stamped.ends_with("/2"), "{stamped}");
        let report = upsert(&pool, Catalogue::Wikidata, 2, &back, None)
            .await
            .unwrap();
        assert_eq!((report.changed, report.unchanged), (0, 1));
        assert_eq!(
            xmin().await,
            stamped,
            "an unchanged card is not written again"
        );
        // A changed identifier is a change.
        let mut changed = card.clone();
        crate::catalogue::add_id(&mut changed.ids, "P846", "5219404");
        let report = upsert(&pool, Catalogue::Wikidata, 2, &[changed], None)
            .await
            .unwrap();
        assert_eq!(report.changed, 1);
        // The drop takes them with the cards.
        drop_catalogue(&pool, Catalogue::Wikidata, |_| {})
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM catalogue_card WHERE ids<>'{}'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    /// A card without identifiers hashes as it did before the column: it is not written again.
    #[test]
    fn a_card_without_ids_keeps_its_hash() {
        let card = Card {
            source_id: "Q1".into(),
            uri: "https://en.wikipedia.org/wiki/Universe".into(),
            r#type: "Thing".into(),
            name: "Universe".into(),
            ..Default::default()
        };
        let row = card.checked(Catalogue::Wikidata).unwrap();
        let text = serde_json::to_string(&row).unwrap();
        assert!(!text.contains("\"ids\""), "{text}");
        let mut with = card.clone();
        crate::catalogue::add_id(&mut with.ids, "P1", "x");
        let text = serde_json::to_string(&with.checked(Catalogue::Wikidata).unwrap()).unwrap();
        assert!(text.contains("\"ids\":{\"P1\":[\"x\"]}"), "{text}");
    }

    /// The table's own checks refuse a row `Card::checked` let through (here a link over the
    /// column's 2048 bytes): that row alone is left out, unstamped and uncounted, and the rest of
    /// its part is written.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_table_s_checks_refuse_one_row_and_keep_its_part(pool: PgPool) {
        ensure_state(&pool, Catalogue::Wikidata).await.unwrap();
        let card = |n: usize| Card {
            source_id: format!("Q{n}"),
            uri: format!("https://en.wikipedia.org/wiki/Item_{n}"),
            r#type: "Thing".into(),
            name: format!("Item {n}"),
            ..Default::default()
        };
        let mut rows: Vec<Row> = (0..4)
            .map(|n| card(n).checked(Catalogue::Wikidata).unwrap())
            .collect();
        rows[2].uri = format!("https://example.org/{}", "a".repeat(3000));
        let mut tx = pool.begin().await.unwrap();
        let report = write_part(&mut tx, Catalogue::Wikidata, 1, &rows)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            (report.inserted, report.rejected, report.unchanged),
            (3, 1, 0)
        );
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT source_id FROM catalogue_card ORDER BY source_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(ids, ["Q0", "Q1", "Q3"]);
        assert_eq!(
            state(&pool, Catalogue::Wikidata)
                .await
                .unwrap()
                .unwrap()
                .cards,
            3
        );
        // Again, with Q2 stored as it was before: the refused version neither replaces nor
        // stamps it, so the import that ends removes it.
        let stored = card(2).checked(Catalogue::Wikidata).unwrap();
        let mut tx = pool.begin().await.unwrap();
        write_part(&mut tx, Catalogue::Wikidata, 1, &[stored])
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        let report = write_part(&mut tx, Catalogue::Wikidata, 2, &rows)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!((report.unchanged, report.rejected), (3, 1));
        assert_eq!(
            finish_import(&pool, Catalogue::Wikidata, 2).await.unwrap(),
            1
        );
    }

    /// The table's caps on a card's texts and lists (`catalogue_card_fits`) are the constants
    /// `Card::checked` holds a card to: a row at every cap is taken, one over any is refused by
    /// the table, and the importer's write leaves each such row out alone (its part is written).
    /// Every type name a card can have is one the table takes.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_table_s_card_caps_are_the_importer_s(pool: PgPool) {
        use crate::catalogue::{
            KEYS_CAP, KEY_CAP, LABELS_CAP, LABEL_MAX_CHARS, LINK_CAP, NAME_CAP, OTHER_NAMES_CAP,
            RELATED_CAP,
        };
        use crate::model::DESCRIPTION_CAP;
        ensure_state(&pool, Catalogue::Wikidata).await.unwrap();
        let base = Card {
            source_id: "Q0".into(),
            uri: "https://en.wikipedia.org/wiki/Item".into(),
            r#type: "Thing".into(),
            name: "Item".into(),
            ..Default::default()
        }
        .checked(Catalogue::Wikidata)
        .unwrap();
        let texts = |n: usize, len: usize, c: char| -> Vec<String> {
            (0..n)
                .map(|i| format!("{i}{}", c.to_string().repeat(len - i.to_string().len())))
                .collect()
        };
        let with = |id: &str, change: &dyn Fn(&mut Row)| {
            let mut row = base.clone();
            row.source_id = id.into();
            change(&mut row);
            row
        };
        // Every list full, each entry at its cap (a label's cap counts characters).
        let at = with("Q1", &|r| {
            r.r#type = "3DModel".into();
            r.name = "n".repeat(NAME_CAP);
            r.other_names = texts(OTHER_NAMES_CAP, NAME_CAP, 'o');
            r.description = Some("d".repeat(DESCRIPTION_CAP));
            r.labels = texts(LABELS_CAP, LABEL_MAX_CHARS, 'é');
            r.keys = texts(KEYS_CAP, KEY_CAP, 'k');
            r.related_uris = texts(RELATED_CAP, LINK_CAP, 'r');
        });
        let over: Vec<Row> = [
            with("Q2", &|r| r.r#type = "schema:Thing".into()),
            with("Q3", &|r| r.name = "n".repeat(NAME_CAP + 1)),
            with("Q4", &|r| r.name = String::new()),
            with("Q5", &|r| {
                r.other_names = texts(OTHER_NAMES_CAP + 1, 8, 'o')
            }),
            with("Q6", &|r| r.other_names = texts(1, NAME_CAP + 1, 'o')),
            with("Q7", &|r| {
                r.description = Some("d".repeat(DESCRIPTION_CAP + 1))
            }),
            with("Q8", &|r| r.description = Some(String::new())),
            with("Q9", &|r| r.labels = texts(LABELS_CAP + 1, 8, 'l')),
            with("Q10", &|r| r.labels = texts(1, LABEL_MAX_CHARS + 1, 'l')),
            with("Q11", &|r| r.keys = texts(KEYS_CAP + 1, 8, 'k')),
            with("Q12", &|r| r.keys = texts(1, KEY_CAP + 1, 'k')),
            with("Q13", &|r| r.related_uris = texts(RELATED_CAP + 1, 8, 'r')),
            with("Q14", &|r| r.related_uris = texts(1, LINK_CAP + 1, 'r')),
        ]
        .into();
        let fits = |row: &Row| {
            let pool = pool.clone();
            let row = row.clone();
            async move {
                sqlx::query_scalar::<_, bool>("SELECT catalogue_card_fits($1,$2,$3,$4,$5,$6,$7)")
                    .bind(&row.r#type)
                    .bind(&row.name)
                    .bind(&row.other_names)
                    .bind(&row.description)
                    .bind(&row.labels)
                    .bind(&row.keys)
                    .bind(&row.related_uris)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert!(fits(&at).await);
        for row in &over {
            assert!(!fits(row).await, "{}", row.source_id);
        }
        let mut part = vec![at];
        part.extend(over.iter().cloned());
        let mut tx = pool.begin().await.unwrap();
        let report = write_part(&mut tx, Catalogue::Wikidata, 1, &part)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!((report.inserted, report.rejected), (1, over.len() as u64));
        let error = sqlx::query("INSERT INTO catalogue_card(catalogue,source,source_id,uri,type,name,keys,content_hash,seen_generation) VALUES('wikidata','wikidata','Q99','https://example.org/','Thing','x',$1,sha256('x'),1)")
            .bind(texts(KEYS_CAP + 1, 8, 'k'))
            .execute(&pool)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("catalogue_card_caps_check"), "{error}");
        let types: Vec<String> = [
            include_str!("../../../../data/schemaorg-types.json"),
            include_str!("../../../../data/local-types.json"),
        ]
        .into_iter()
        .flat_map(|text| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(text)
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
        let refused: Vec<String> = sqlx::query_scalar(
            "SELECT t FROM unnest($1::text[]) t WHERE NOT is_card_type(t) ORDER BY t",
        )
        .bind(&types)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(refused, Vec::<String>::new(), "{} types", types.len());
    }
}
