//! The Podcast Index catalogue: one card per live podcast feed, from Podcast Index's weekly
//! database (`podcastindex_feeds.db.tgz`, an SQLite file in a gzipped tar).
//!
//! A run downloads the archive and unpacks its database into the catalogue's directory (5 GB
//! today), reads the feeds that are not dead in ID order, and deletes the file when it is done.
//! The card's link is the feed's URL; its keys are the podcast's GUID (`podcast:guid:`), its
//! Apple Podcasts ID (`podcast:apple:`), and the `url:` keys of its Podcast Index page, of the
//! feed's original URL and of the podcast's own site (only a site exactly one feed names: a
//! hosting platform's page that many feeds name is no one podcast's). Labels are its categories,
//! fame its Podcast Index popularity (0-9). A Podcast Index card backs no link: the feed is
//! fetched for its episodes, and every link of the podcast joins the card's group (`join`).
//!
//! The database is new each week: an update checks the archive's version, and when it is new,
//! reads it whole and writes only the changed cards ([`diff::Sink`]). A database that can't be
//! read as it is (a broken archive, no Podcast Index table), an update that would remove more
//! than a tenth of the cards, and a full import that reads no live feed (the runner's `empty`)
//! are refused ([`Job::refuse`]): the unpacked database is deleted, nothing is removed for it,
//! and that version is not downloaded again; the importer waits for the next week's.
use super::{
    bulk,
    diff::{self, Sink},
    failure::Failure,
    fetch::{self, Input},
    run::{Importer, Job, Run, UpdateEnd},
    store::State,
    Card, Catalogue,
};
use crate::config::Config;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

/// The official database.
pub const DATABASE: &str = "https://public.podcastindex.org/podcastindex_feeds.db.tgz";
/// The database's name in the archive and in the catalogue's directory.
const FILE: &str = "podcastindex_feeds.db";
/// The most bytes read of the archive (1.85 GB today) and of the database in it (5.1 GB).
const ARCHIVE_MAX: u64 = 8 << 30;
const DATABASE_MAX: u64 = 12 << 30;
/// What a run needs free in the catalogue's directory: room for the unpacked database at its cap
/// ([`DATABASE_MAX`]; 5.1 GB today). The cards' share of the database is sized apart (it may be
/// on another disk).
const DISK_NEED: u64 = DATABASE_MAX;
/// The most feeds read (4.8M today).
pub const FEEDS_CAP: u64 = 50_000_000;
/// The most distinct site links counted while reading (4.7M feeds name one today); past it,
/// further sites are taken as named once (and logged).
const SHARED_SITES_CAP: usize = 16_000_000;

/// Set when the run that started a blocking download or read is over (finished, failed or cut
/// off): the thread stops at its next megabyte or its next SQLite progress check.
#[derive(Clone, Default)]
struct Stop(Arc<AtomicBool>);
impl Stop {
    fn stopped(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}
/// Sets its [`Stop`] when dropped (the run's future ends or is dropped).
struct StopOnDrop(Stop);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0 .0.store(true, Ordering::Relaxed);
    }
}

/// The importer.
pub struct PodcastIndex {
    client: fetch::Client,
    input: Input,
    /// The catalogue's directory (`catalogues.dir/podcastindex`): what its unpacked database
    /// already holds counts toward a run's disk need.
    dir: Option<std::path::PathBuf>,
}
impl PodcastIndex {
    pub fn new(input: Input, contact: &str) -> Result<Self> {
        Ok(Self {
            client: fetch::client(contact, &[])?,
            input,
            dir: None,
        })
    }
    /// The catalogue's directory, as the configuration names it.
    pub fn configured(mut self, config: &Config) -> Self {
        self.dir = Some(config.catalogues.work_dir(Catalogue::Podcastindex));
        self
    }
    /// The database to read: a local `.db` file as it is; else the archive, downloaded and
    /// unpacked into `dir` (kept for a resumed run of the same version).
    async fn database(&self, dir: &Path, version: &str, stop: &Stop) -> Result<std::path::PathBuf> {
        if let Input::File(file) = &self.input {
            if file.extension().is_some_and(|e| e == "db") {
                return Ok(file.clone());
            }
        }
        let db = dir.join(FILE);
        let marker = dir.join(format!("{FILE}.version"));
        if tokio::fs::read_to_string(&marker).await.ok().as_deref() == Some(version) && db.exists()
        {
            return Ok(db);
        }
        let _ = tokio::fs::remove_file(&marker).await;
        // A part file of its own: a download cut off (its thread may still be writing) never
        // shares one with the next.
        let part = dir.join(format!(
            "{FILE}.part-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{FILE}.part"))
                {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
        }
        let input = self.input.clone();
        let client = self.client.clone();
        let handle = tokio::runtime::Handle::current();
        let to = part.clone();
        let stop = stop.clone();
        let unpacked = tokio::task::spawn_blocking(move || -> Result<()> {
            let body = input.open(&client, &handle, ARCHIVE_MAX)?;
            // The decompressed stream within the database's cap and the archive's headers.
            unpack(
                flate2::read::GzDecoder::new(body).take(DATABASE_MAX + (1 << 20)),
                &to,
                &input.at(),
                &stop,
            )
        })
        .await
        .map_err(|_| anyhow::Error::from(Failure::new("panic")))
        .and_then(|r| r);
        if let Err(error) = unpacked {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(error);
        }
        tokio::fs::rename(&part, &db).await?;
        tokio::fs::write(&marker, version).await?;
        Ok(db)
    }
    async fn run(
        &self,
        job: &mut Job<'_>,
        version: String,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<()> {
        // A database refused before is not downloaded again (a full import asked for reads it).
        job.reading(json!(version));
        if job.refused_before(&json!(version)) {
            let shown = super::run::shown_version(&json!(version));
            return Err(job.still_refused(format!("database {shown}")));
        }
        // A full import cut off on another database starts over, in a generation of its own.
        let attempted = job.cursor().and_then(|c| c.get("version")).cloned();
        job.start_over_on_new_version(attempted.as_ref(), &json!(version))
            .await?;
        let resumed_at = job
            .cursor()
            .filter(|c| c.get("version").and_then(Value::as_str) == Some(version.as_str()))
            .and_then(|c| c.get("after"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        // The download's and the read's threads stop when this run is over, however it ends.
        let stop = Stop::default();
        let _stop = StopOnDrop(stop.clone());
        let db = match self.database(job.dir(), &version, &stop).await {
            Ok(db) => db,
            Err(error) => return Err(self.broken(job, &version, error).await),
        };
        let mut sink = Sink::new(job, None);
        // An update reads the whole file again (its removals are the cards it did not read);
        // a full import resumes after the last feed it wrote.
        let after = if job.run() == Run::Import {
            resumed_at
        } else {
            0
        };
        let at_text = self.input.at();
        let path = db.clone();
        let reading = stop.clone();
        let mut parts =
            fetch::batches(move |sink| read(&path, after, &at_text, &reading, FEEDS_CAP, sink));
        while let Some(part) = parts.recv().await {
            let part = match part {
                Ok(part) => part,
                Err(error) => return Err(self.broken(job, &version, error).await),
            };
            let last = part
                .last()
                .and_then(|c| c.source_id.parse::<i64>().ok())
                .unwrap_or(after);
            sink.write(job, part, json!({"version": version, "after": last}))
                .await?;
        }
        let finished = sink
            .finish(job, json!({"version": version, "phase": "removing"}))
            .await?;
        self.cleanup(job.dir()).await;
        if finished == diff::Finished::Refused {
            let shown = super::run::shown_version(&json!(version));
            let note = format!("database {shown} would remove more than a tenth of the cards");
            return Err(job.refuse(json!(version), "refused", note));
        }
        job.upstream_version(
            &at.map_or_else(|| version.clone(), |a| a.format("%Y-%m-%d").to_string()),
        )
        .await?;
        job.set_position(json!({"version": version}));
        if let Some(at) = at {
            job.set_upstream_at(at);
        }
        Ok(())
    }
    /// The end of a run whose database can't be read as it is (a broken archive, one over a cap,
    /// a database that is no Podcast Index database: `archive`, `size`, `database`, `schema`):
    /// its file is removed and the version refused ([`Job::refuse`]), so it is not downloaded
    /// again. Any other failure (a download that broke off, the disk) is the run's own, tried
    /// again.
    async fn broken(
        &self,
        job: &mut Job<'_>,
        version: &str,
        error: anyhow::Error,
    ) -> anyhow::Error {
        let class = error
            .downcast_ref::<Failure>()
            .or_else(|| error.chain().find_map(|c| c.downcast_ref::<Failure>()))
            .map(|f| f.class);
        match class {
            Some(class @ ("archive" | "size" | "database" | "schema")) => {
                self.cleanup(job.dir()).await;
                let shown = super::run::shown_version(&json!(version));
                job.refuse(json!(version), class, format!("database {shown}"))
            }
            _ => error,
        }
    }
    /// The unpacked database and its marker, once a run has read it.
    async fn cleanup(&self, dir: &Path) {
        if matches!(&self.input, Input::File(f) if f.extension().is_some_and(|e| e == "db")) {
            return;
        }
        let _ = tokio::fs::remove_file(dir.join(FILE)).await;
        let _ = tokio::fs::remove_file(dir.join(format!("{FILE}.version"))).await;
    }
}

#[async_trait]
impl Importer for PodcastIndex {
    fn catalogue(&self) -> Catalogue {
        Catalogue::Podcastindex
    }
    fn source(&self) -> Option<String> {
        diff::source_of(&self.input, DATABASE)
    }
    /// [`DISK_NEED`], less what an unpacked database a cut-off run kept already holds; for a local
    /// database (`--from FILE.db`, a sample), none: nothing is unpacked.
    fn disk_need(&self, _run: Run, _state: &State) -> u64 {
        if matches!(&self.input, Input::File(f) if f.extension().is_some_and(|e| e == "db")) {
            return 0;
        }
        let kept = self
            .dir
            .as_ref()
            .and_then(|d| std::fs::metadata(d.join(FILE)).ok())
            .map_or(0, |m| m.len());
        DISK_NEED.saturating_sub(kept)
    }
    async fn import(&self, job: &mut Job<'_>) -> Result<()> {
        let (version, at) = self.input.version(&self.client).await?;
        self.run(job, version, at).await
    }
    /// An update; a full import instead when one was asked for (`--request`). The version read
    /// last is not read again: the update finishes without a change; one refused ends it at once
    /// ([`Job::still_refused`]).
    async fn update(&self, job: &mut Job<'_>) -> Result<UpdateEnd> {
        if job.state().import_requested.is_some() {
            return Ok(UpdateEnd::NeedsImport(super::run::REQUESTED));
        }
        let (version, at) = self.input.version(&self.client).await?;
        if job
            .position()
            .and_then(|p| p.get("version"))
            .and_then(Value::as_str)
            == Some(version.as_str())
        {
            return Ok(UpdateEnd::Done);
        }
        self.run(job, version, at).await?;
        Ok(UpdateEnd::Done)
    }
}

/// The importer `pinakesd` runs; none without the operator's contact (`http.contact`).
pub fn importer(config: &Config) -> Option<Arc<dyn Importer>> {
    if config.egress.contact.is_empty() {
        if !config.catalogues.enabled(Catalogue::Podcastindex) {
            return None;
        }
        tracing::warn!(
            catalogue = "podcastindex",
            "the Podcast Index importer starts only with http.contact set (the database is asked for with the operator's contact)"
        );
        return None;
    }
    let input = Input::Url(url::Url::parse(DATABASE).expect("the official URL"));
    match PodcastIndex::new(input, &config.egress.contact) {
        Ok(importer) => Some(Arc::new(importer.configured(config))),
        Err(error) => {
            tracing::warn!(catalogue = "podcastindex", error = %crate::resolver::error_class(&error), "the Podcast Index importer did not start");
            None
        }
    }
}

/// Unpack the database from the archive stream into `to`: its first entry named like the
/// database, within [`DATABASE_MAX`] bytes, whole (an archive that ends inside it is an error).
fn unpack<R: Read>(stream: R, to: &Path, at: &str, stop: &Stop) -> Result<()> {
    let mut tar = bulk::Tar::new(stream);
    while let Some(entry) = tar.next_entry()? {
        if entry.path.rsplit('/').next() != Some(FILE) {
            continue;
        }
        if entry.size > DATABASE_MAX {
            anyhow::bail!(Failure::new("size").at(at.to_owned()));
        }
        let mut file = std::fs::File::create(to)
            .map_err(|_| Failure::new("disk").at(to.display().to_string()))?;
        let mut data = tar.data();
        let mut buffer = vec![0u8; 1 << 20];
        let mut copied = 0u64;
        loop {
            if stop.stopped() {
                anyhow::bail!(Failure::new("stopped").at(at.to_owned()));
            }
            let n = match data.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => anyhow::bail!(Failure::new("download").at(at.to_owned())),
            };
            file.write_all(&buffer[..n])
                .map_err(|_| Failure::new("disk").at(to.display().to_string()))?;
            copied += n as u64;
        }
        if copied != entry.size {
            anyhow::bail!(Failure::new("archive").at(at.to_owned()));
        }
        file.sync_all()?;
        return Ok(());
    }
    anyhow::bail!(Failure::new("archive").at(at.to_owned()))
}

/// The columns a card reads.
const COLUMNS: &str = "id,url,title,link,itunesId,originalUrl,itunesAuthor,language,episodeCount,popularityScore,podcastGuid,description,category1,category2,category3,category4,category5,category6,category7,category8,category9,category10,newestItemPubdate,explicit,imageUrl";
/// What is read of each, texts cut (SQLite counts characters): links to 2,048, the description to
/// 4,096, the title and author to 512, the language, GUID and categories to 64.
const SELECT: &str = "id,substr(url,1,2048),substr(title,1,512),substr(link,1,2048),itunesId,substr(originalUrl,1,2048),substr(itunesAuthor,1,512),substr(language,1,64),episodeCount,popularityScore,substr(podcastGuid,1,64),substr(description,1,4096),substr(category1,1,64),substr(category2,1,64),substr(category3,1,64),substr(category4,1,64),substr(category5,1,64),substr(category6,1,64),substr(category7,1,64),substr(category8,1,64),substr(category9,1,64),substr(category10,1,64),newestItemPubdate,explicit,substr(imageUrl,1,2048)";

/// A hostile database file can do little: SQLite in defensive mode, no trust in its schema, and
/// every string or blob at most [`VALUE_CAP`] bytes; a statement stops when the run is over
/// (`stop`) or after [`READ_DEADLINE`].
fn harden(db: &rusqlite::Connection, stop: &Stop) -> rusqlite::Result<()> {
    use rusqlite::{config::DbConfig, limits::Limit};
    db.busy_timeout(Duration::from_secs(5))?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    db.set_limit(Limit::SQLITE_LIMIT_LENGTH, VALUE_CAP);
    db.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, 100_000);
    db.set_limit(Limit::SQLITE_LIMIT_EXPR_DEPTH, 100);
    db.pragma_update(None, "cell_size_check", true)?;
    let stop = stop.clone();
    let until = std::time::Instant::now() + READ_DEADLINE;
    db.progress_handler(
        PROGRESS_STEPS,
        Some(move || stop.stopped() || std::time::Instant::now() > until),
    );
    Ok(())
}
/// The longest string or blob SQLite gives (bytes): well above any real row's (each text read
/// is cut by `substr`), so no real row fails the run; it bounds what one value can hold.
const VALUE_CAP: i32 = 64 << 20;
/// The longest a database's reading may take (both passes; today's takes minutes): a crafted
/// file whose pages loop can't keep the thread for ever.
const READ_DEADLINE: Duration = Duration::from_secs(6 * 3600);
/// SQLite steps between two checks of the stop flag and the deadline.
const PROGRESS_STEPS: i32 = 100_000;
/// Read the live feeds after `after` (by ID) from the database at `path` as cards, in parts.
/// Each of its two passes reads at most `cap` rows ([`FEEDS_CAP`]).
fn read(
    path: &Path,
    after: i64,
    at: &str,
    stop: &Stop,
    cap: u64,
    sink: &mut dyn FnMut(Vec<Card>) -> bool,
) -> Result<()> {
    use rusqlite::{OpenFlags, OptionalExtension};
    let failure = || Failure::new("database").at(at.to_owned());
    let db = rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| failure())?;
    harden(&db, stop).map_err(|_| failure())?;
    // The table must be there with every column read.
    let found: Option<String> = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='podcasts'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|_| failure())?;
    let found = found.ok_or_else(failure)?;
    // A plain table: no virtual table, no generated column, and no view or trigger in the file.
    // The text checks first; then SQLite itself says which columns are hidden (`hidden` 2 or 3:
    // generated; 1: a virtual table's), however the table's SQL spells them.
    let upper = found.to_ascii_uppercase();
    let others: i64 = db
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type IN ('view','trigger')",
            [],
            |r| r.get(0),
        )
        .map_err(|_| failure())?;
    if !COLUMNS.split(',').all(|c| found.contains(c))
        || upper.contains("VIRTUAL")
        || upper.contains("GENERATED")
        || upper.contains(" AS (")
        || others > 0
    {
        anyhow::bail!(Failure::new("schema").at(at.to_owned()));
    }
    let hidden: i64 = db
        .query_row(
            "SELECT count(*) FROM pragma_table_xinfo('podcasts') WHERE hidden<>0",
            [],
            |r| r.get(0),
        )
        .map_err(|_| failure())?;
    if hidden > 0 {
        anyhow::bail!(Failure::new("schema").at(at.to_owned()));
    }
    if stop.stopped() {
        anyhow::bail!(Failure::new("stopped").at(at.to_owned()));
    }
    // Site links several feeds name, by their `url:` key (two spellings of one link are one).
    let mut shared = std::collections::HashSet::new();
    {
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut q = db
            .prepare("SELECT substr(link,1,2048) FROM podcasts WHERE dead=0 AND link<>''")
            .map_err(|_| failure())?;
        let mut rows = q.query([]).map_err(|_| failure())?;
        let mut counted = 0u64;
        while let Some(row) = rows.next().map_err(|_| failure())? {
            // The first pass's rows count against the same cap as the second's.
            counted += 1;
            if counted > cap {
                anyhow::bail!(Failure::new("size").at(at.to_owned()));
            }
            if stop.stopped() {
                anyhow::bail!(Failure::new("stopped").at(at.to_owned()));
            }
            let Some(key) = row
                .get::<_, String>(0)
                .ok()
                .as_deref()
                .and_then(web)
                .and_then(|l| super::link_key(&l))
            else {
                continue;
            };
            let hash = key_hash(&key);
            if seen.contains(&hash) {
                shared.insert(hash);
            } else if seen.len() < SHARED_SITES_CAP {
                seen.insert(hash);
            } else if seen.len() == SHARED_SITES_CAP {
                tracing::warn!(
                    catalogue = "podcastindex",
                    cap = SHARED_SITES_CAP,
                    "more site links than counted: the rest are taken as named by one feed"
                );
                seen.insert(hash);
            }
        }
    }
    let mut q = db
        .prepare(&format!(
            "SELECT {SELECT} FROM podcasts WHERE dead=0 AND id>?1 ORDER BY id"
        ))
        .map_err(|_| failure())?;
    let mut rows = q.query([after]).map_err(|_| failure())?;
    let mut part = Vec::with_capacity(fetch::PART);
    let mut read = 0u64;
    while let Some(row) = rows.next().map_err(|_| failure())? {
        read += 1;
        if read > cap {
            anyhow::bail!(Failure::new("size").at(at.to_owned()));
        }
        if stop.stopped() {
            anyhow::bail!(Failure::new("stopped").at(at.to_owned()));
        }
        let text = |i: usize| -> String {
            row.get::<_, Option<String>>(i)
                .ok()
                .flatten()
                .unwrap_or_default()
        };
        let int = |i: usize| -> i64 { row.get::<_, Option<i64>>(i).ok().flatten().unwrap_or(0) };
        let feed = Feed {
            id: int(0),
            url: text(1),
            title: text(2),
            link: text(3),
            itunes_id: int(4),
            original_url: text(5),
            author: text(6),
            language: text(7),
            episodes: int(8),
            popularity: int(9),
            guid: text(10),
            description: text(11),
            categories: (12..22).map(text).filter(|c| !c.is_empty()).collect(),
            newest: int(22),
            explicit: int(23) != 0,
            image_url: text(24),
        };
        let named_by_several = |link: &str| {
            web(link)
                .and_then(|l| super::link_key(&l))
                .is_some_and(|key| shared.contains(&key_hash(&key)))
        };
        if let Some(card) = card(&feed, named_by_several) {
            part.push(card);
        }
        if part.len() >= fetch::PART && !sink(std::mem::take(&mut part)) {
            return Ok(());
        }
    }
    if !part.is_empty() {
        sink(part);
    }
    Ok(())
}

/// A 64-bit hash of a link key (the shared-site set holds these, not the links).
fn key_hash(key: &str) -> u64 {
    u64::from_le_bytes(
        blake3::hash(key.as_bytes()).as_bytes()[..8]
            .try_into()
            .expect("eight bytes"),
    )
}
/// One feed's row.
#[derive(Clone, Debug, Default)]
pub struct Feed {
    pub id: i64,
    pub url: String,
    pub title: String,
    pub link: String,
    pub itunes_id: i64,
    pub original_url: String,
    pub author: String,
    pub language: String,
    pub episodes: i64,
    pub popularity: i64,
    pub guid: String,
    pub description: String,
    pub categories: Vec<String>,
    /// Unix time of its newest episode.
    pub newest: i64,
    pub explicit: bool,
    pub image_url: String,
}
fn web(link: &str) -> Option<String> {
    let link = link.trim();
    let url = url::Url::parse(link).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && link.len() <= 2048
        && !crate::capability::is_capability(link))
    .then(|| link.to_owned())
}
/// Hosts (and their subdomains) that serve paid subscribers' private feeds: a feed there is
/// someone's subscription, never imported.
pub const PRIVATE_FEED_HOSTS: &[&str] = &[
    "patreon.com",
    "supercast.com",
    "supercast.tech",
    "supportingcast.fm",
    "glow.fm",
    "memberful.com",
    "steadyhq.com",
];
/// Whether a feed path segment marks a private feed: `private` (in any case, with or without a
/// file extension, as in a subscriber's `/private/<token>.rss`).
fn private_segment(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or_default();
    stem.eq_ignore_ascii_case("private")
}
/// Words of a feed URL's host or path that say the feed is someone's subscription: beside an
/// opaque token ([`token_segment`]) they make the feed private.
pub const SUBSCRIPTION_WORDS: &[&str] = &[
    "private",
    "premium",
    "member",
    "members",
    "subscriber",
    "subscribers",
    "subscription",
    "subscriptions",
    "supporter",
    "supporters",
    "patron",
    "patrons",
    "vip",
    "exclusive",
    "paid",
];
fn subscription_word(word: &str) -> bool {
    SUBSCRIPTION_WORDS
        .iter()
        .any(|w| word.eq_ignore_ascii_case(w))
}
/// The words of a URL's host and path: its runs of ASCII letters and digits.
fn url_words(url: &url::Url) -> Vec<String> {
    let host = url.host_str().unwrap_or_default();
    host.split(|c: char| !c.is_ascii_alphanumeric())
        .chain(url.path().split(|c: char| !c.is_ascii_alphanumeric()))
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}
/// Whether a path segment holds an opaque token: a run of letters and digits (no `-`, `_` or
/// `.` between them) of at least 32 characters with both a letter and a digit, or of at least 20
/// with a lower-case letter, an upper-case letter and a digit; or a run of hex digits and dashes
/// (a UUID) with at least 32 hex digits, a letter and a digit among them. Public hosts name
/// shows by such IDs too (Castbox, Fountain, Omny's UUIDs): a token makes a feed private only
/// beside a [`SUBSCRIPTION_WORDS`] word.
fn token_segment(segment: &str) -> bool {
    let dashed_hex = segment
        .split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
        .any(|run| {
            run.bytes().filter(u8::is_ascii_hexdigit).count() >= 32
                && run.bytes().any(|b| b.is_ascii_digit())
                && run.bytes().any(|b| b.is_ascii_alphabetic())
        });
    dashed_hex
        || segment
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|run| {
                let (lower, upper, digit) = (
                    run.bytes().any(|b| b.is_ascii_lowercase()),
                    run.bytes().any(|b| b.is_ascii_uppercase()),
                    run.bytes().any(|b| b.is_ascii_digit()),
                );
                (run.len() >= 32 && (lower || upper) && digit)
                    || (run.len() >= 20 && lower && upper && digit)
            })
}
/// Whether a feed URL is a private feed: on a host of [`PRIVATE_FEED_HOSTS`], with a path
/// segment `private` ([`private_segment`]) or an opaque token ([`token_segment`]) beside a word
/// of a subscription in its host or path ([`SUBSCRIPTION_WORDS`]), or with a query key that
/// carries a credential (`token`, `key`, `auth`, `access`, `secret`, `sig`, `signature`, `password`, and
/// names ending in one, such as `access_token` or `api_key`; or a `uid` with a `hash`). A
/// subscriber's token in a public index still opens their subscription.
pub fn private_feed(link: &str) -> bool {
    let Ok(url) = url::Url::parse(link.trim()) else {
        return false;
    };
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if PRIVATE_FEED_HOSTS
        .iter()
        .any(|h| host == *h || host.ends_with(&format!(".{h}")))
    {
        return true;
    }
    let segments: Vec<&str> = url.path_segments().into_iter().flatten().collect();
    if segments.iter().any(|s| private_segment(s))
        || (segments.iter().any(|s| token_segment(s))
            && url_words(&url).iter().any(|w| subscription_word(w)))
    {
        return true;
    }
    let keys: Vec<String> = url
        .query_pairs()
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();
    let credential = |k: &str| {
        const WORDS: [&str; 8] = [
            "token",
            "key",
            "auth",
            "access",
            "secret",
            "sig",
            "signature",
            "password",
        ];
        WORDS
            .iter()
            .any(|w| k == *w || k.ends_with(&format!("_{w}")) || k.ends_with(&format!("-{w}")))
            || k.ends_with("token")
            || k.ends_with("apikey")
            // `auth…` (`authkey`, `authorization`), not a feed's `author`.
            || (k.starts_with("auth") && !k.starts_with("author"))
            || k == "authorization"
    };
    keys.iter().any(|k| credential(k))
        || (keys.iter().any(|k| k == "uid") && keys.iter().any(|k| k == "hash"))
}
/// The card of a feed; `shared` says whether a site link is named by several feeds. A private
/// feed ([`private_feed`]) or one without a title makes none.
pub fn card(feed: &Feed, shared: impl Fn(&str) -> bool) -> Option<Card> {
    // A feed without a usable title has no name to show (the table refuses such a card).
    if feed.id <= 0 || private_feed(&feed.url) || !super::usable_name(&feed.title) {
        return None;
    }
    let uri = web(&feed.url)?;
    let mut keys = Vec::new();
    if let Some(guid) = crate::also_on::media::guid(&feed.guid) {
        keys.push(format!("podcast:guid:{guid}"));
    }
    if feed.itunes_id > 0 {
        keys.push(format!("podcast:apple:{}", feed.itunes_id));
    }
    keys.extend(super::link_key(&format!(
        "https://podcastindex.org/podcast/{}",
        feed.id
    )));
    if let Some(original) = web(&feed.original_url).filter(|o| *o != uri) {
        keys.extend(super::link_key(&original));
    }
    let site = web(&feed.link).filter(|l| *l != uri && !shared(&feed.link));
    if let Some(site) = &site {
        keys.extend(super::link_key(site));
    }
    let mut details = serde_json::Map::new();
    let short = |t: &str, cap: usize| {
        let mut t = t.trim().to_owned();
        crate::model::truncate(&mut t, cap);
        t
    };
    if !feed.author.trim().is_empty() {
        details.insert("author".into(), json!(short(&feed.author, 256)));
    }
    if !feed.language.trim().is_empty() && feed.language.len() <= 32 {
        details.insert("language".into(), json!(feed.language.trim()));
    }
    if let Some(site) = web(&feed.link).filter(|l| l.len() <= 2048) {
        details.insert("website".into(), json!(site));
    }
    if feed.explicit {
        details.insert("explicit".into(), json!(true));
    }
    if let Some(image) = super::artwork(&feed.image_url) {
        details.insert("card".into(), json!({"image": image}));
    }
    let ids = ids(feed, &uri);
    Some(Card {
        source_id: feed.id.to_string(),
        uri,
        r#type: "PodcastSeries".into(),
        name: feed.title.clone(),
        description: Some(feed.description.clone()).filter(|d| !d.trim().is_empty()),
        labels: feed.categories.clone(),
        keys,
        fame: (feed.popularity.clamp(0, 9) as f32) / 9.0,
        details,
        ids,
        ..Card::default()
    })
}
/// A feed's identifiers, kept as data under Podcast Index's column names: its Apple Podcasts ID
/// (`itunesId`), its GUID (`podcastGuid`), its original URL where it is not the feed's own
/// (`originalUrl`) and the podcast's site (`link`), whether or not other feeds name it.
fn ids(feed: &Feed, uri: &str) -> crate::catalogue::Ids {
    let mut ids = crate::catalogue::Ids::new();
    if feed.itunes_id > 0 {
        crate::catalogue::add_id(&mut ids, "itunesId", feed.itunes_id.to_string());
    }
    let guid = feed.guid.trim();
    if !guid.is_empty() {
        crate::catalogue::add_id(&mut ids, "podcastGuid", guid);
    }
    if let Some(original) = web(&feed.original_url).filter(|o| o != uri) {
        crate::catalogue::add_id(&mut ids, "originalUrl", original);
    }
    if let Some(site) = web(&feed.link) {
        crate::catalogue::add_id(&mut ids, "link", site);
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn feed() -> Feed {
        Feed {
            id: 920666,
            url: "https://feeds.simplecast.com/54nAGcIl".into(),
            title: "The Daily".into(),
            link: "https://www.nytimes.com/the-daily".into(),
            itunes_id: 1200361736,
            original_url: "http://rss.art19.com/the-daily".into(),
            author: "The New York Times".into(),
            language: "en".into(),
            episodes: 2700,
            popularity: 9,
            guid: "AEAD4C23-6BF5-58C6-A2C6-A6B28D128CB6".into(),
            description: "This is what the news should sound like.".into(),
            categories: vec!["news".into(), "daily".into()],
            newest: 1_795_400_000,
            explicit: false,
            image_url: String::new(),
        }
    }

    #[test]
    fn a_feed_becomes_a_card_with_its_podcast_keys() {
        let made = card(&feed(), |_| false).unwrap();
        let row = made.checked(Catalogue::Podcastindex).unwrap();
        assert_eq!(row.uri, "https://feeds.simplecast.com/54nAGcIl");
        assert_eq!(row.r#type, "PodcastSeries");
        assert_eq!(row.fame, 1.0);
        assert_eq!(row.labels, ["news", "daily"]);
        assert!(
            row.keys
                .contains(&"podcast:guid:aead4c23-6bf5-58c6-a2c6-a6b28d128cb6".to_owned()),
            "{:?}",
            row.keys
        );
        assert!(row.keys.contains(&"podcast:apple:1200361736".to_owned()));
        // Its identifiers as data, the site even where several feeds name it.
        let ids = |shared: bool| card(&feed(), move |_| shared).unwrap().ids;
        assert_eq!(row.ids["itunesId"], ["1200361736"]);
        assert_eq!(
            row.ids["podcastGuid"],
            ["AEAD4C23-6BF5-58C6-A2C6-A6B28D128CB6"]
        );
        assert_eq!(row.ids["originalUrl"], ["http://rss.art19.com/the-daily"]);
        assert_eq!(ids(true), ids(false));
        assert_eq!(ids(true)["link"], ["https://www.nytimes.com/the-daily"]);
        for link in [
            "https://podcastindex.org/podcast/920666",
            "http://rss.art19.com/the-daily",
            "https://www.nytimes.com/the-daily",
        ] {
            let key = super::super::link_key(link).unwrap();
            assert!(row.keys.contains(&key), "{link}");
        }
        // A site several feeds name is no key of this one.
        let shared = card(&feed(), |l| l.contains("nytimes"))
            .unwrap()
            .checked(Catalogue::Podcastindex)
            .unwrap();
        assert!(!shared
            .keys
            .contains(&super::super::link_key("https://www.nytimes.com/the-daily").unwrap()));
        // Its artwork, only over https.
        let image = |url: &str| {
            let mut feed = feed();
            feed.image_url = url.into();
            let card = card(&feed, |_| false).unwrap();
            card.details.get("card").map(|c| c["image"].clone())
        };
        let art = "https://image.simplecastcdn.com/daily.jpg";
        assert_eq!(image(art), Some(json!(art)));
        assert_eq!(image("http://example.org/daily.jpg"), None);
        // No address of the reader's own network.
        for private in [
            "https://127.0.0.1:8443/a.jpg",
            "https://[::1]/a.jpg",
            "https://nas/a.jpg",
        ] {
            assert_eq!(image(private), None, "{private}");
        }
        // A Wikimedia file only shows with its licence checked and its credit.
        for file in [
            "https://upload.wikimedia.org/wikipedia/commons/a/ab/X.jpg",
            "https://commons.wikimedia.org/wiki/Special:FilePath/X.jpg",
            "https://en.wikipedia.org/wiki/Special:FilePath/X.jpg",
            "https://i0.wp.com/upload.wikimedia.org/wikipedia/commons/a/ab/X.jpg",
        ] {
            assert_eq!(image(file), None, "{file}");
        }
        // No link, no card; a feed with no GUID or Apple ID keeps its other keys.
        let mut bare = feed();
        bare.url = "not a link".into();
        assert!(card(&bare, |_| false).is_none());
        let mut bare = feed();
        bare.guid = "".into();
        bare.itunes_id = 0;
        let row = card(&bare, |_| false)
            .unwrap()
            .checked(Catalogue::Podcastindex)
            .unwrap();
        assert!(row.keys.iter().all(|k| k.starts_with("url:")));
    }

    /// The fixture database (real rows of Podcast Index's database) reads as cards in ID order,
    /// from after a given ID.
    #[test]
    fn the_database_reads_live_feeds_in_id_order() {
        let path = std::path::PathBuf::from(format!(
            "{}/tests/fixtures/catalogue/podcastindex/podcastindex_feeds.db",
            env!("CARGO_MANIFEST_DIR")
        ));
        let mut cards = Vec::new();
        read(&path, 0, "test", &Stop::default(), FEEDS_CAP, &mut |part| {
            cards.extend(part);
            true
        })
        .unwrap();
        assert!(cards.len() >= 5, "{}", cards.len());
        let ids: Vec<i64> = cards.iter().map(|c| c.source_id.parse().unwrap()).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        for card in &cards {
            card.checked(Catalogue::Podcastindex).unwrap();
        }
        let mut later = Vec::new();
        read(
            &path,
            ids[1],
            "test",
            &Stop::default(),
            FEEDS_CAP,
            &mut |part| {
                later.extend(part);
                true
            },
        )
        .unwrap();
        assert_eq!(later.len(), cards.len() - 2);
        // Not a database, or one without the table: a failure, never a panic.
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.db");
        std::fs::write(&junk, b"not sqlite at all").unwrap();
        assert!(read(&junk, 0, "t", &Stop::default(), FEEDS_CAP, &mut |_| true).is_err());
    }

    /// A dead feed makes no card; a site two feeds name (in any spelling) is neither's key; a
    /// view in the file is refused.
    #[test]
    fn dead_feeds_and_shared_sites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        std::fs::copy(
            format!(
                "{}/tests/fixtures/catalogue/podcastindex/podcastindex_feeds.db",
                env!("CARGO_MANIFEST_DIR")
            ),
            &path,
        )
        .unwrap();
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute("UPDATE podcasts SET dead=1 WHERE id=1", [])
                .unwrap();
            c.execute(
                "UPDATE podcasts SET link='https://shared.example/' WHERE id=2",
                [],
            )
            .unwrap();
            c.execute(
                "UPDATE podcasts SET link='https://SHARED.example' WHERE id=4",
                [],
            )
            .unwrap();
        }
        let mut cards = Vec::new();
        read(&path, 0, "t", &Stop::default(), FEEDS_CAP, &mut |part| {
            cards.extend(part);
            true
        })
        .unwrap();
        assert!(cards.iter().all(|c| c.source_id != "1"), "a dead feed");
        let shared = super::super::link_key("https://shared.example/").unwrap();
        for id in ["2", "4"] {
            let card = cards.iter().find(|c| c.source_id == id).unwrap();
            assert!(!card.keys.contains(&shared), "{id}: {:?}", card.keys);
        }
        {
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute("CREATE VIEW v AS SELECT 1", []).unwrap();
        }
        let failed = read(&path, 0, "t", &Stop::default(), FEEDS_CAP, &mut |_| true).unwrap_err();
        assert_eq!(failed.downcast_ref::<Failure>().unwrap().class, "schema");
    }

    /// A generated column is refused however its `AS` is spelled, with no `GENERATED` and no
    /// space before the bracket (`AS(`, `AS` and a new line, `AS/**/(`), computed when read or
    /// stored: SQLite says the column is hidden. The file as published still imports.
    #[test]
    fn a_generated_column_is_refused_however_spelled() {
        let fixture = format!(
            "{}/tests/fixtures/catalogue/podcastindex/podcastindex_feeds.db",
            env!("CARGO_MANIFEST_DIR")
        );
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.db");
        std::fs::copy(&fixture, &plain).unwrap();
        let mut cards = Vec::new();
        read(&plain, 0, "t", &Stop::default(), FEEDS_CAP, &mut |part| {
            cards.extend(part);
            true
        })
        .unwrap();
        assert!(!cards.is_empty());
        for (n, column) in [
            "description TEXT AS(title)",
            "description TEXT AS\n(title)",
            "description TEXT AS/**/(title)",
            "description TEXT AS(title) STORED",
            "description TEXT AS\n(title) STORED",
            "description TEXT AS/**/(title) STORED",
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(format!("{n}.db"));
            std::fs::copy(&fixture, &path).unwrap();
            {
                // The table built again with `description` generated, its rows copied.
                let c = rusqlite::Connection::open(&path).unwrap();
                let sql: String = c
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE name='podcasts'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                let names: Vec<String> = c
                    .prepare(
                        "SELECT name FROM pragma_table_info('podcasts') WHERE name<>'description'",
                    )
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                let names = names.join(",");
                c.execute_batch(&format!(
                    "ALTER TABLE podcasts RENAME TO old; {}; INSERT INTO podcasts({names}) SELECT {names} FROM old; DROP TABLE old;",
                    sql.replace("description TEXT NOT NULL", column)
                ))
                .unwrap();
                let generated: i64 = c
                    .query_row(
                        "SELECT count(*) FROM pragma_table_xinfo('podcasts') WHERE hidden IN (2,3)",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(generated, 1, "{column:?}");
            }
            let failed =
                read(&path, 0, "t", &Stop::default(), FEEDS_CAP, &mut |_| true).expect_err(column);
            assert_eq!(
                failed.downcast_ref::<Failure>().unwrap().class,
                "schema",
                "{column:?}"
            );
        }
    }

    /// Private feeds make no card: on a private-feed host, or with a credential in the query;
    /// a public feed with an ordinary query does.
    /// A feed whose title carries a credential (the table refuses such a name) makes no card.
    #[test]
    fn a_title_with_a_credential_makes_no_card() {
        let feed = |title: &str| Feed {
            id: 7,
            url: "https://feeds.example.org/show.xml".into(),
            title: title.into(),
            ..Feed::default()
        };
        assert!(card(&feed("//:a@&A"), |_| false).is_none());
        assert!(card(&feed("https://user:secret@example.org/"), |_| false).is_none());
        assert!(card(&feed("A show"), |_| false).is_some());
    }

    #[test]
    fn a_feed_whose_link_the_table_refuses_is_a_refused_card() {
        // Found by `any_row_gives_a_valid_card_or_none`: links that read as a profile (`…/@a`),
        // which no card may hold. The card is counted `rejected` and a stored copy stays
        // (`an_update_counts_its_refused_and_unchanged_cards`), never removed for it.
        let at = |url: &str| Feed {
            url: url.into(),
            ..feed()
        };
        for link in ["https://a.aa/a/a@a", "https://a.aa/a/$@a"] {
            let refused = card(&at(link), |_| false).expect("a card");
            assert_eq!(
                refused.checked(Catalogue::Podcastindex).err(),
                Some(crate::catalogue::Reject::Uri),
                "{link}"
            );
        }
        let plain = card(&at("https://a.aa/a/a"), |_| false).expect("a card");
        assert!(plain.checked(Catalogue::Podcastindex).is_ok());
    }
    #[test]
    fn private_feeds_are_never_imported() {
        let feed = |url: &str| Feed {
            id: 7,
            url: url.into(),
            title: "A show".into(),
            ..Feed::default()
        };
        for private in [
            "https://www.patreon.com/rss/someone?auth=abc",
            "https://www.patreon.com/rss/someone",
            "https://show.supercast.com/feeds/Zm9vYmFy",
            "https://feeds.supportingcast.fm/a.rss",
            "https://glow.fm/rss/1/2/",
            "https://example.org/feed.xml?token=abc123",
            "https://example.org/feed.xml?access_token=abc",
            "https://example.org/feed.xml?api_key=abc",
            "https://example.org/feed.xml?apiKey=abc",
            "https://example.org/feed.xml?Signature=abc&Expires=1",
            "https://example.org/feed.xml?uid=12&hash=ab12",
            "https://example.org/feed.xml?password=x",
            "https://example.org/feed.xml?authkey=x",
            "https://example.org/feed.xml?Authorization=x",
            // A subscriber's feed whose token is in its path, on a host that also serves public
            // feeds.
            "https://api.substack.com/feed/podcast/1234/s/5678/private/8f1c2d3e-4b5a-6789-abcd-ef0123456789.rss",
            "https://example.org/feed/private/abc.rss",
            "https://example.org/PRIVATE/feed.xml",
            "https://example.org/feeds/private.rss",
            // A long opaque token beside a word that says the feed is someone's subscription.
            "https://feeds.example.org/subscriber/3f9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c.rss",
            "https://example.org/premium/rss/aB3dE5fG7hJ9kL1mN3pQ",
            "https://members.example.org/feed/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2ln",
            "https://example.org/supporters-feed/3f9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c",
            "https://vip.example.fm/rss/aB3dE5fG7hJ9kL1mN3pQ.xml",
            // A UUID (or other long hex with dashes) beside a subscription word.
            "https://example.org/subscriber/8f1c2d3e-4b5a-6789-abcd-ef0123456789.rss",
            "https://example.org/subscription/8F1C2D3E-4B5A-6789-ABCD-EF0123456789",
            "https://example.org/subscriptions/feed/8f1c2d3e4b5a-6789abcd-ef0123456789-0a1b2c3d",
            "https://members.example.org/feed/8f1c2d3e-4b5a-6789-abcd-ef0123456789/podcast.xml",
            "https://subscriptions.example.org/feed/3f9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c",
        ] {
            assert!(private_feed(private), "{private}");
            assert!(card(&feed(private), |_| false).is_none(), "{private}");
        }
        for public in [
            "https://feeds.example.org/show.xml",
            "https://example.org/feed.xml?format=xml&page=2",
            "https://example.org/feed.xml?uid=12",
            "https://example.org/?feed=podcast&author=3",
            "https://anchor.fm/s/abc/podcast/rss",
            "https://www.omnycontent.com/d/playlist/e73c998e-6e60-432f-8610-ae210140c5b1/a91018a4-ea4f-4130-bf55-ae270180c327/44710ecc-10bb-48d1-93c7-ae270180c33e/podcast.rss",
            "https://feeds.megaphone.fm/ADL9840290619",
            "https://feeds.simplecast.com/54nAGcIl",
            "https://feeds.acast.com/public/shows/5e7b7a1f2f4e8b0012345678",
            "https://feeds.soundcloud.com/users/soundcloud:users:123456789/sounds.rss",
            "https://feeds.example.org/the-very-long-history-of-rome-podcast-2024-edition.xml",
            "https://example.org/privateer/feed.xml",
            "https://example.org/shows/private-eye.rss",
            // Long IDs public hosts give their shows, with no word of a subscription beside them.
            "https://rss.castbox.fm/everest/3f9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c.xml",
            "https://feeds.fountain.fm/aB3dE5fG7hJ9kL1mN3pQ",
            "https://feeds.feedburner.com/TheHistoryOfRome2024",
            "https://anchor.fm/s/3f9a8b7c/podcast/rss",
            "https://feeds.buzzsprout.com/1234567.rss",
            "https://example.org/rss/aB3dE5fG7hJ9kL1mN3pQ",
            "https://example.org/feed/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2ln",
            // A UUID alone names a show on public hosts.
            "https://feeds.redcircle.com/8f1c2d3e-4b5a-6789-abcd-ef0123456789",
            "https://example.org/feeds/8f1c2d3e-4b5a-6789-abcd-ef0123456789.rss",
            "https://example.org/subscribe-to-the-show/feed.xml",
        ] {
            assert!(!private_feed(public), "{public}");
            assert!(card(&feed(public), |_| false).is_some(), "{public}");
        }
    }

    #[test]
    fn the_archive_is_unpacked_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("x.db");
        let body = b"SQLite format 3\0rest";
        let archive = super::super::software::tests::tar(&[("./podcastindex_feeds.db", body)]);
        unpack(&archive[..], &to, "t", &Stop::default()).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), body);
        // Cut inside the database's bytes (the header is 512).
        assert!(unpack(&archive[..520], &to, "t", &Stop::default()).is_err());
        let other = super::super::software::tests::tar(&[("./other.db", body)]);
        assert!(unpack(&other[..], &to, "t", &Stop::default()).is_err());
        // A run that is over stops the copy.
        let stop = Stop::default();
        drop(StopOnDrop(stop.clone()));
        let failed = unpack(&archive[..], &to, "t", &stop).unwrap_err();
        assert_eq!(failed.downcast_ref::<Failure>().unwrap().class, "stopped");
    }

    /// Both passes count their rows against the cap: a resumed read whose second pass reads few
    /// rows still stops on the first pass's; a run that is over stops the read.
    #[test]
    fn the_reads_are_capped_and_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        std::fs::copy(
            format!(
                "{}/tests/fixtures/catalogue/podcastindex/podcastindex_feeds.db",
                env!("CARGO_MANIFEST_DIR")
            ),
            &path,
        )
        .unwrap();
        let rows: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM podcasts WHERE dead=0 AND link<>''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(rows > 3, "{rows}");
        let last: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row("SELECT max(id) FROM podcasts", [], |r| r.get(0))
            .unwrap();
        let cap = rows as u64 - 1;
        // From the last ID on, the second pass reads nothing: the first pass's rows decide.
        let failed = read(&path, last, "t", &Stop::default(), cap, &mut |_| true).unwrap_err();
        assert_eq!(failed.downcast_ref::<Failure>().unwrap().class, "size");
        assert!(
            read(&path, last, "t", &Stop::default(), rows as u64, &mut |_| {
                true
            })
            .is_ok()
        );
        let stop = Stop::default();
        drop(StopOnDrop(stop.clone()));
        let failed = read(&path, 0, "t", &stop, FEEDS_CAP, &mut |_| true).unwrap_err();
        assert_eq!(failed.downcast_ref::<Failure>().unwrap().class, "stopped");
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]
        /// Property: any row gives no card, or a card the table takes, whose link is the feed's; or
        /// one it refuses for that link alone (a link that reads as a post or a profile: counted
        /// `rejected`, a stored copy kept), every other field of it valid.
        #[test]
        fn any_row_gives_a_valid_card_or_none(url in "(https?://[a-z]{1,8}\\.[a-z]{2,3}/[ -~]{0,30})|[ -~]{0,20}",
            title in "\\PC{0,80}", guid in "[0-9a-fA-F-]{0,40}", link in "[ -~]{0,40}", cats in proptest::collection::vec("\\PC{0,25}", 0..10),
            popularity in -5i64..40, id in -2i64..1_000_000_000) {
            let feed = Feed { id, url: url.clone(), title, guid, link, categories: cats, popularity, ..Feed::default() };
            if let Some(card) = card(&feed, |_| false) {
                let checked = match card.checked(Catalogue::Podcastindex) {
                    Err(crate::catalogue::Reject::Uri) => {
                        let mut plain = card.clone();
                        plain.uri = "https://a.aa/feed".into();
                        plain.checked(Catalogue::Podcastindex)
                    }
                    checked => checked,
                };
                prop_assert!(checked.is_ok(), "{:?}: {:?}", card, checked.as_ref().err());
                let row = checked.unwrap();
                prop_assert!((0.0..=1.0).contains(&row.fame));
                prop_assert!(row.labels.iter().all(|l| super::super::label(l).as_deref() == Some(l.as_str())));
                prop_assert!(row.keys.iter().all(|k| super::super::valid_key(k)));
            }
        }
        /// Property: a feed URL of public shapes (slugs, numbers, UUIDs, short IDs, the long IDs
        /// public hosts use: 32 hex, 20 base62, a CamelCase name with a year) on a host that is not
        /// listed is public, whatever opaque token it holds, unless a word of a subscription is in
        /// its host or path; the same URL with a `private` segment anywhere is private, and so is
        /// one with an opaque token and a subscription word anywhere; neither makes a card.
        #[test]
        fn a_private_segment_or_a_token_with_a_subscription_word_makes_any_feed_private(
            host in "[a-z]{3,10}\\.example\\.(org|com|fm)",
            segments in proptest::collection::vec(prop_oneof![
                "[a-z]{1,12}(-[a-z0-9]{1,12}){0,8}",
                "[0-9]{1,19}",
                "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
                "[A-Za-z0-9]{1,12}",
                "[0-9a-f]{32}",
                "[A-Za-z0-9]{20}",
                "[A-Z][a-z]{3,8}[A-Z][a-z]{3,8}[0-9]{4}",
            ], 0..6),
            ext in "(\\.rss|\\.xml)?",
            word in prop::sample::select(SUBSCRIPTION_WORDS.to_vec()),
            token in prop_oneof![
                "[a-z][A-Z][0-9][A-Za-z0-9]{17,60}(\\.rss)?",
                "[0-9][a-f][0-9a-f]{30,62}(\\.rss)?",
                "[0-9][a-f][0-9a-f]{6}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(\\.rss)?",
                "[0-9][A-F][0-9A-F]{6}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{12}",
                "[0-9][a-f][0-9a-f]{10}(-[0-9a-f]{12}){2}(-[0-9a-f]{4,12}){0,4}",
            ],
            at in any::<proptest::sample::Index>(),
            word_at in any::<proptest::sample::Index>(),
        ) {
            let url = |segments: &[String]| format!("https://{host}/{}{ext}", segments.join("/"));
            let worded = |u: &str| url_words(&url::Url::parse(u).unwrap()).iter().any(|w| subscription_word(w));
            let public = url(&segments);
            prop_assume!(!worded(&public));
            prop_assert!(!private_feed(&public), "{}", public);
            // A token alone stays public.
            let mut with = segments.clone();
            with.insert(at.index(segments.len() + 1), token.clone());
            let alone = url(&with);
            prop_assert!(!private_feed(&alone), "{}", alone);
            // With a subscription word as a segment of its own anywhere, it is private.
            with.insert(word_at.index(with.len() + 1), word.to_owned());
            let private = url(&with);
            prop_assert!(private_feed(&private), "{}", private);
            // So is a `private` segment, with or without a token.
            let mut marked = segments.clone();
            marked.insert(at.index(segments.len() + 1), "private".into());
            prop_assert!(private_feed(&url(&marked)), "{}", url(&marked));
            for private in [private, url(&marked)] {
                let feed = Feed { id: 7, url: private, title: "A show".into(), ..Feed::default() };
                prop_assert!(card(&feed, |_| false).is_none());
            }
        }
        /// Fuzz: any bytes as an archive unpack to nothing or fail, never panic.
        #[test]
        fn any_archive_bytes_end_without_a_panic(bytes in proptest::collection::vec(any::<u8>(), 0..3000)) {
            let dir = tempfile::tempdir().unwrap();
            let _ = unpack(&bytes[..], &dir.path().join("x.db"), "t", &Stop::default());
        }
        /// Fuzz: an archive entry that passes the tar checks (its header's checksum right) around
        /// arbitrary bytes, its stated size the bytes' or any other (past the cap too), the archive
        /// cut anywhere, unpacks or fails, never panics. Whole, the database's entry unpacks to its
        /// bytes; one stating more than the cap fails `size`; cut inside its bytes, it fails.
        #[test]
        fn any_archive_entry_unpacks_or_fails(
            path in prop_oneof![
                Just("./podcastindex_feeds.db".to_owned()),
                Just("podcastindex_feeds.db".to_owned()),
                Just("./other.db".to_owned()),
                "[a-z./_]{0,30}",
            ],
            body in proptest::collection::vec(any::<u8>(), 0..3000),
            stated in prop_oneof![
                Just(None),
                (0u64..4000).prop_map(Some),
                Just(Some(DATABASE_MAX + 1)),
            ],
            cut in any::<proptest::sample::Index>(),
            whole in any::<bool>(),
        ) {
            let size = stated.unwrap_or(body.len() as u64);
            let mut archive = super::super::software::tests::tar_header(&path, size).to_vec();
            archive.extend(&body);
            archive.extend(vec![0u8; (512 - body.len() % 512) % 512]);
            archive.extend([0u8; 1024]);
            let end = if whole { archive.len() } else { cut.index(archive.len()) };
            let dir = tempfile::tempdir().unwrap();
            let to = dir.path().join("x.db");
            let unpacked = unpack(&archive[..end], &to, "t", &Stop::default());
            let database = path.rsplit('/').next() == Some(FILE);
            if database && end >= 512 && size > DATABASE_MAX {
                let failed = unpacked.unwrap_err();
                prop_assert_eq!(failed.downcast_ref::<Failure>().unwrap().class, "size");
            } else if database && size == body.len() as u64 && end >= 512 + body.len() {
                prop_assert!(unpacked.is_ok());
                prop_assert_eq!(std::fs::read(&to).unwrap(), body);
            } else if database && end < 512 + size.min(body.len() as u64) as usize {
                prop_assert!(unpacked.is_err());
            }
        }
    }
}
