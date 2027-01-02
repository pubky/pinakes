//! The ODbL derivative database as a static file: the licence notice, then one `osm_place` row per
//! line (`OSM_DUMP_LINE`), then, while the OSM catalogue is on, one imported place per line
//! (`OSM_DUMP_CATALOGUE_LINE`, with the renames the updates saw), the renames of objects with no imported place, and the successors found, gzip-compressed. The daemon writes it from one read-only snapshot
//! every `limits.osm_dump_every_hours` into a temporary file and renames it into place, so a
//! reader always sees a whole file; the API only serves that file and never reads the database
//! for it. A lock file keeps it to one writer per directory, across daemons.
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio::sync::watch;
use utoipa::ToSchema;

/// The file name, in `osm.dump_dir`.
pub const FILE: &str = "osm_place.ndjson.gz";
/// The lock file, in `osm.dump_dir`: whoever holds it writes, and every temporary file is then a
/// leftover.
pub const LOCK: &str = "osm_place.ndjson.gz.lock";
/// One writer per process; the lock file keeps it to one per directory.
static WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The public dump line format (see [`OsmDumpPlace`]); a new `osm_place` column is not exported
/// until it is added here, to the schema and to docs/api.md.
pub const OSM_DUMP_LINE: &str = "SELECT jsonb_build_object('osm_type',osm_type,'osm_id',osm_id,'name',name,'type',type,'type_path',type_path,'category',category,\
    'point',CASE WHEN point IS NULL THEN NULL ELSE jsonb_build_object('lat',ST_Y(point),'lon',ST_X(point)) END,\
    'bbox',bbox,'address',address,'tags',tags,'display_name',display_name,'status',status,'fetched_at',fetched_at,'versions',versions) \
    FROM osm_place WHERE NOT EXISTS (SELECT 1 FROM suppression_address s WHERE s.uri='https://www.openstreetmap.org/'||osm_type||'/'||osm_id) ORDER BY osm_type,osm_id";
/// An earlier name of an OSM object that has no imported place now (a removed card's renames),
/// as a dump line.
pub const OSM_DUMP_RENAME_LINE: &str = "SELECT jsonb_build_object('from','rename','osm_type',r.osm_type,'osm_id',r.osm_id,'name',r.old_name,'category',r.old_category,'new_name',r.new_name,'until',r.changed_at) \
    FROM osm_rename r WHERE NOT EXISTS (SELECT 1 FROM catalogue_card c WHERE c.catalogue='osm' AND c.source_id=r.osm_type||'/'||r.osm_id) AND NOT EXISTS (SELECT 1 FROM suppression_address s WHERE s.uri='https://www.openstreetmap.org/'||r.osm_type||'/'||r.osm_id) ORDER BY r.osm_type,r.osm_id,r.changed_at";
/// A deleted OSM object's successor, as a dump line.
pub const OSM_DUMP_SUCCESSOR_LINE: &str = "SELECT jsonb_build_object('from','successor','old_type',old_type,'old_id',old_id,'new_type',new_type,'new_id',new_id,'basis',basis,'found_at',found_at) \
    FROM osm_successor WHERE NOT EXISTS (SELECT 1 FROM suppression_address s WHERE s.uri='https://www.openstreetmap.org/'||old_type||'/'||old_id) AND NOT EXISTS (SELECT 1 FROM suppression_address s WHERE s.uri='https://www.openstreetmap.org/'||new_type||'/'||new_id) ORDER BY old_type,old_id";
/// A named OSM object an update removed, as a dump line.
pub const OSM_DUMP_REMOVED_LINE: &str = "SELECT jsonb_build_object('from','removed','osm_type',osm_type,'osm_id',osm_id,'name',name,'category',category,'point',jsonb_build_object('lat',ST_Y(point),'lon',ST_X(point)),'removed_at',removed_at) \
    FROM osm_removed WHERE NOT EXISTS (SELECT 1 FROM suppression_address s WHERE s.uri='https://www.openstreetmap.org/'||osm_type||'/'||osm_id) ORDER BY osm_type,osm_id";
/// One imported place of the OSM catalogue as a dump line, in `OSM_DUMP_LINE`'s shape (its
/// `type_path` filled in by the writer), with `from` `catalogue`, its other names and the renames
/// an update saw (`replaced`).
pub const OSM_DUMP_CATALOGUE_LINE: &str = "SELECT jsonb_build_object('osm_type',split_part(c.source_id,'/',1),'osm_id',split_part(c.source_id,'/',2)::bigint,'name',c.name,'type',c.type,'type_path',NULL,'category',c.details->>'category',\
    'point',CASE WHEN c.point IS NULL THEN NULL ELSE jsonb_build_object('lat',ST_Y(c.point),'lon',ST_X(c.point)) END,\
    'bbox',c.details->'bbox','address',coalesce(c.details->'address','{}'::jsonb),'tags',coalesce(c.details->'tags','{}'::jsonb),'display_name',NULL,'status','ok','fetched_at',c.updated_at,'versions','{}'::jsonb,\
    'from','catalogue','other_names',to_jsonb(c.other_names),'replaced',coalesce(r.replaced,'[]'::jsonb)) \
    FROM catalogue_card c LEFT JOIN (SELECT osm_type||'/'||osm_id AS source_id,jsonb_agg(jsonb_build_object('name',old_name,'category',old_category,'until',changed_at) ORDER BY changed_at) AS replaced FROM osm_rename GROUP BY 1) r ON r.source_id=c.source_id \
    WHERE c.catalogue='osm' ORDER BY c.source_id";

pub fn path(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// The first line of the file.
pub fn notice() -> Value {
    json!({"notice":crate::resolver::osm::ATTRIBUTION,"licence":"ODbL-1.0","licence_url":"https://opendatacommons.org/licenses/odbl/1-0/","attribution_url":"https://www.openstreetmap.org/copyright","table":"osm_place"})
}

/// When the file was last written, if it exists.
pub fn written_at(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(path(dir)).and_then(|m| m.modified()).ok()
}

/// How long until the file is due: zero when it is missing or older than `every`.
pub fn due_in(dir: &Path, every: Duration) -> Duration {
    written_at(dir)
        .and_then(|at| at.elapsed().ok().or(Some(Duration::ZERO)))
        .map_or(Duration::ZERO, |age| every.saturating_sub(age))
}

/// A temporary file of this writer's own (`{FILE}.{pid}.{random}.tmp`): two writers never write
/// into one file.
pub fn temp_path(dir: &Path) -> PathBuf {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).unwrap_or_default();
    let random: String = random.iter().map(|b| format!("{b:02x}")).collect();
    dir.join(format!("{FILE}.{}.{random}.tmp", std::process::id()))
}
/// Take the directory's lock file without waiting: `None` while another writer holds it. The lock
/// goes with the returned file.
pub fn lock(dir: &Path) -> std::io::Result<Option<std::fs::File>> {
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}
/// Delete the temporary files an interrupted writer left; call it holding the lock. Returns how
/// many went.
pub fn remove_temps(dir: &Path) -> std::io::Result<usize> {
    let mut removed = 0;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&format!("{FILE}.")) && name.ends_with(".tmp") {
            std::fs::remove_file(entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// At startup: remove the temporary files an interrupted writer left, under the lock (none
/// while another writer holds it, nothing when the directory does not exist yet).
pub fn remove_leftovers(dir: &Path) -> std::io::Result<usize> {
    if !dir.is_dir() {
        return Ok(0);
    }
    match lock(dir)? {
        Some(_lock) => remove_temps(dir),
        None => Ok(0),
    }
}

/// Write the file from one read-only snapshot and rename it into place; returns the places
/// written. `catalogue`: the OSM catalogue is on, and its places are written too. On any failure
/// the previous file stays and the temporary one is removed. Refused while another writer holds
/// the directory's lock.
pub async fn write(pool: &PgPool, dir: &Path, catalogue: bool) -> Result<usize> {
    let _one = WRITER.lock().await;
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("dump directory {}", dir.display()))?;
    let lock = lock(dir)?.context("another writer holds the dump directory's lock")?;
    remove_temps(dir)?;
    let tmp = temp_path(dir);
    match write_to(pool, &tmp, catalogue).await {
        Ok(places) => replace(dir, tmp, lock).await.map(|()| places),
        Err(error) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(error)
        }
    }
}

/// Rename `tmp` into place and sync the directory, in one blocking task that holds the
/// directory's `lock` until its last file operation, so a cancelled write never frees the lock
/// while its rename is still to come. On a failure the temporary file is removed.
async fn replace(dir: &Path, tmp: PathBuf, lock: std::fs::File) -> Result<()> {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        let _lock = lock;
        let replaced = (|| -> Result<()> {
            #[cfg(test)]
            before_rename(&dir);
            std::fs::rename(&tmp, path(&dir))?;
            // The rename is durable once the directory is.
            std::fs::File::open(&dir)?.sync_all()?;
            Ok(())
        })();
        if replaced.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        replaced
    })
    .await?
}

/// A test's pause before a writer's final rename, by dump directory.
#[cfg(test)]
pub(crate) type Pause = std::sync::Arc<dyn Fn() + Send + Sync>;
#[cfg(test)]
pub(crate) static BEFORE_RENAME: std::sync::Mutex<Vec<(PathBuf, Pause)>> =
    std::sync::Mutex::new(Vec::new());
#[cfg(test)]
fn before_rename(dir: &Path) {
    let pause = BEFORE_RENAME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(at, _)| at == dir)
        .map(|(_, pause)| pause.clone());
    if let Some(pause) = pause {
        pause();
    }
}

async fn write_to(pool: &PgPool, tmp: &Path, catalogue: bool) -> Result<usize> {
    use futures_util::TryStreamExt;
    let (lines, mut received) = tokio::sync::mpsc::channel::<String>(256);
    let file = tmp.to_owned();
    // Compression and file writes are blocking work, off the async workers.
    let writer = tokio::task::spawn_blocking(move || -> Result<()> {
        let out = std::fs::File::create(&file)?;
        let mut gz = flate2::write::GzEncoder::new(
            std::io::BufWriter::new(out),
            flate2::Compression::default(),
        );
        while let Some(line) = received.blocking_recv() {
            gz.write_all(line.as_bytes())?;
            gz.write_all(b"\n")?;
        }
        gz.finish()?.into_inner()?.sync_all()?;
        Ok(())
    });
    let read = async {
        let mut tx = pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        // A large table takes longer than any request: no statement timeout for this read.
        sqlx::query("SET LOCAL statement_timeout = 0")
            .execute(&mut *tx)
            .await?;
        lines.send(notice().to_string()).await?;
        let mut rows = sqlx::query_scalar::<_, Value>(OSM_DUMP_LINE).fetch(&mut *tx);
        let mut places = 0;
        while let Some(row) = rows.try_next().await? {
            lines.send(row.to_string()).await?;
            places += 1;
        }
        drop(rows);
        if catalogue {
            let mut rows = sqlx::query_scalar::<_, Value>(OSM_DUMP_CATALOGUE_LINE).fetch(&mut *tx);
            while let Some(mut row) = rows.try_next().await? {
                let path = crate::model::type_path(row["type"].as_str().unwrap_or("Place"));
                row["type_path"] = json!(path);
                lines.send(row.to_string()).await?;
                places += 1;
            }
            drop(rows);
            for query in [
                OSM_DUMP_RENAME_LINE,
                OSM_DUMP_SUCCESSOR_LINE,
                OSM_DUMP_REMOVED_LINE,
            ] {
                let mut rows = sqlx::query_scalar::<_, Value>(query).fetch(&mut *tx);
                while let Some(row) = rows.try_next().await? {
                    lines.send(row.to_string()).await?;
                }
            }
        }
        tx.commit().await?;
        anyhow::Ok(places)
    };
    let read = read.await;
    drop(lines);
    // A failed write closes the channel too: its own error comes first.
    writer.await??;
    read
}

/// How often [`run`] looks whether a place in the file was taken down.
const DOWN_CHECK: Duration = Duration::from_secs(60);
/// Whether an OpenStreetMap object was taken down since `since`.
pub async fn holds_suppressed(pool: &PgPool, since: DateTime<Utc>) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM suppression o JOIN suppression_address s USING(item_id) WHERE o.suppressed_at>=$1 AND s.uri LIKE 'https://www.openstreetmap.org/%')")
        .bind(since)
        .fetch_one(pool)
        .await?)
}
/// Keep the file current: write it when it is missing or stale (another daemon sharing the
/// directory may have written it), checking again after `every`; and within a minute of a place
/// in it being taken down. A failed write is retried after five minutes. Shutdown cancels a write
/// in progress: the previous file stays, and the next start (or the next writer) removes the
/// temporary one.
pub async fn run(
    pool: PgPool,
    dir: PathBuf,
    every: Duration,
    catalogue: bool,
    mut shutdown: watch::Receiver<bool>,
) {
    let leftovers = dir.clone();
    match tokio::task::spawn_blocking(move || remove_leftovers(&leftovers)).await {
        Ok(Ok(0)) => {}
        Ok(Ok(removed)) => tracing::info!(removed, "removed leftover ODbL dump temporary files"),
        Ok(Err(error)) => {
            tracing::warn!(error = %crate::resolver::log_error(&error), "could not remove leftover ODbL dump files")
        }
        Err(error) => {
            tracing::warn!(error = %crate::resolver::log_error(&error), "could not remove leftover ODbL dump files")
        }
    }
    // An order from here on may be missing from the file: a write takes a while, and an order's
    // time is when it began, a little before others see it.
    let mut snapshot =
        written_at(&dir).map(|at| DateTime::<Utc>::from(at) - chrono::Duration::hours(1));
    let mut pause = due_in(&dir, every).min(DOWN_CHECK);
    loop {
        tokio::select! { _=shutdown.changed()=>break, _=tokio::time::sleep(pause)=>{} }
        let due = due_in(&dir, every);
        if !due.is_zero() {
            let stale = match snapshot {
                Some(at) => holds_suppressed(&pool, at).await.unwrap_or(false),
                None => false,
            };
            if !stale {
                pause = due.min(DOWN_CHECK);
                continue;
            }
        }
        let began = Utc::now();
        let started = std::time::Instant::now();
        let written =
            tokio::select! { _=shutdown.changed()=>break, r=write(&pool, &dir, catalogue)=>r };
        crate::telemetry::background_pass("osm_dump", &written);
        pause = match written {
            Ok(places) => {
                // How long its one snapshot stayed open.
                let elapsed_ms = started.elapsed().as_millis() as u64;
                snapshot = Some(began - chrono::Duration::seconds(30));
                tracing::info!(places, elapsed_ms, file=%path(&dir).display(), "ODbL dump written");
                every.min(DOWN_CHECK)
            }
            Err(error) => {
                tracing::warn!(error=%crate::resolver::log_error(&error), "ODbL dump failed; retrying in five minutes");
                Duration::from_secs(300)
            }
        };
    }
}

/// First line of the OSM dump: the ODbL notice.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct OsmDumpNotice {
    notice: String,
    #[schema(example = "ODbL-1.0")]
    licence: String,
    licence_url: String,
    attribution_url: String,
    #[schema(example = "osm_place")]
    table: String,
}
/// One cached OSM object per line after the notice; every field is present, null where unknown.
/// The projection is explicit (`OSM_DUMP_LINE`): internal columns never reach the dump.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct OsmDumpPlace {
    #[schema(example = "node")]
    osm_type: String,
    #[schema(example = 240109189)]
    osm_id: i64,
    #[schema(required = true)]
    name: Option<String>,
    /// Schema.org type, e.g. `City`.
    r#type: String,
    type_path: Vec<String>,
    /// OSM `key/value` category, e.g. `place/city`.
    #[schema(required = true)]
    category: Option<String>,
    /// Null for cached missing objects.
    #[schema(required = true)]
    point: Option<crate::model::Point>,
    /// `[min_lon, min_lat, max_lon, max_lat]`.
    #[schema(required = true)]
    bbox: Option<Vec<f64>>,
    #[schema(value_type = Object)]
    address: Value,
    /// Allowlisted OSM tags.
    #[schema(value_type = Object)]
    tags: Value,
    #[schema(required = true)]
    display_name: Option<String>,
    /// `ok` or `missing`.
    status: String,
    fetched_at: DateTime<Utc>,
    /// Every derived document served publicly, keyed by the version hash that change entries
    /// and pinned resource documents name.
    #[schema(value_type = Object)]
    versions: Value,
}
/// One place of the OSM catalogue's import per line after the cached objects, while the catalogue
/// is on: an `OsmDumpPlace` (`display_name` null, `status` `ok`, `fetched_at` the card's last
/// write, `versions` empty) with three more fields; every field is present.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct OsmDumpImportedPlace {
    #[serde(flatten)]
    place: OsmDumpPlace,
    /// `catalogue`.
    #[schema(example = "catalogue")]
    from: String,
    /// Its other names (`name:*`, `alt_name`, …).
    other_names: Vec<String>,
    /// Its earlier, unrelated names, oldest first: `name`, `category`, `until` (when it was
    /// replaced).
    #[schema(value_type = Vec<Object>)]
    replaced: Value,
}
/// A dump line: the notice first, then one place per line.
#[derive(ToSchema)]
#[allow(dead_code, clippy::large_enum_variant)]
#[serde(untagged)]
pub enum OsmDumpLine {
    Notice(OsmDumpNotice),
    Place(OsmDumpPlace),
    Imported(OsmDumpImportedPlace),
    Rename(OsmDumpRename),
    Successor(OsmDumpSuccessor),
    Removed(OsmDumpRemoved),
}
/// After the imported places, while the OSM catalogue is on: an earlier name of an OSM object
/// that has no imported place now.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct OsmDumpRename {
    /// `rename`.
    #[schema(example = "rename")]
    from: String,
    osm_type: String,
    osm_id: i64,
    /// The earlier name.
    name: String,
    #[schema(required = true)]
    category: Option<String>,
    /// The name that replaced it.
    new_name: String,
    until: DateTime<Utc>,
}
/// After the renames, while the OSM catalogue is on: a deleted OSM object's successor.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct OsmDumpSuccessor {
    /// `successor`.
    #[schema(example = "successor")]
    from: String,
    old_type: String,
    old_id: i64,
    new_type: String,
    new_id: i64,
    /// `wikidata` or `changeset`.
    basis: String,
    found_at: DateTime<Utc>,
}
/// After the successors, while the OSM catalogue is on: a named OSM object an update removed (it
/// was deleted), as its card last was.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct OsmDumpRemoved {
    /// `removed`.
    #[schema(example = "removed")]
    from: String,
    osm_type: String,
    osm_id: i64,
    name: String,
    #[schema(required = true)]
    category: Option<String>,
    point: crate::model::Point,
    removed_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Arc, Mutex};

    /// A write cancelled at its last step (shutdown) keeps the directory's lock until its rename
    /// is done: another writer can neither take the lock nor publish while the cancelled write's
    /// rename is still to come, and once it has gone the next writer's file stays in place.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_cancelled_write_keeps_the_lock_until_its_rename_is_done(pool: PgPool) {
        let dir = std::env::temp_dir().join(format!("pinakes-cancelled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write(&pool, &dir, false).await.unwrap();
        let before = std::fs::read(path(&dir)).unwrap();
        // Writer A stops before its rename until `go`.
        let (paused, reached) = std::sync::mpsc::channel::<()>();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        BEFORE_RENAME.lock().unwrap().push((
            dir.clone(),
            Arc::new(move || {
                let _ = paused.send(());
                let _ = wait.lock().unwrap().recv();
            }),
        ));
        let a = {
            let (pool, dir) = (pool.clone(), dir.clone());
            tokio::spawn(async move { write(&pool, &dir, false).await })
        };
        tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(10)))
            .await
            .unwrap()
            .expect("writer A reached its rename");
        a.abort();
        assert!(a.await.unwrap_err().is_cancelled());
        // A's rename is still to come: B neither takes the lock nor publishes.
        assert!(lock(&dir).unwrap().is_none(), "the lock is free");
        let refused = write(&pool, &dir, false).await.unwrap_err();
        assert!(format!("{refused:#}").contains("lock"), "{refused:#}");
        assert_eq!(std::fs::read(path(&dir)).unwrap(), before);
        go.send(()).unwrap();
        BEFORE_RENAME.lock().unwrap().retain(|(at, _)| at != &dir);
        // A's file work ends, its file in place, and the lock is free again.
        let mut free = false;
        for _ in 0..500 {
            if lock(&dir).unwrap().is_some() {
                free = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(free, "the lock was never released");
        let a_file = std::fs::metadata(path(&dir)).unwrap().ino();
        write(&pool, &dir, false).await.unwrap();
        let b_file = std::fs::metadata(path(&dir)).unwrap().ino();
        assert_ne!(a_file, b_file);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            std::fs::metadata(path(&dir)).unwrap().ino(),
            b_file,
            "B's file stays in place"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
