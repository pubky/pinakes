//! The GLEIF catalogue: one card per legal entity with a Legal Entity Identifier, from GLEIF's
//! golden copy (CC0), published three times a day.
//!
//! A full import streams the level 1 file (`lei2`, one CSV file in a ZIP archive, 0.5 GB today)
//! and joins three kinds of data to each record: its level 2 relationships (the `rr` file: direct
//! and ultimate parent, branch of, fund manager, sub-fund and feeder of), and GLEIF's mapping files
//! of other identifiers to LEIs (BIC, ISIN, MIC, OpenCorporates, QCC). The relationships and
//! mappings are held in memory while the level 1 file streams by (a few hundred megabytes; nothing
//! is written to disk). An update reads the delta files GLEIF publishes with each copy: the level
//! 1 and level 2 records changed in the last day, week or month, whichever covers the time since
//! the copy read last; what a delta does not name (the mapped identifiers, the relationships of an
//! entity whose record changed but not its relationships) carries over from the stored card. A
//! gap longer than a month, and a month since the last full import, ask for a full import (it
//! also brings the mapping files up to date).
//!
//! A card's link is the entity's page on gleif.org (its root `lei:<LEI>`, as the `gleif` source
//! roots it, so a shared gleif.org link and the card are one card), its key `lei:<LEI>` (the key
//! a Wikidata item's LEI, P1278, gives), its facts those the `gleif` source shows. A record whose
//! registration is annulled or a duplicate is no card.
use super::{
    csv::{self, Record},
    diff::Sink,
    failure::Failure,
    fetch::{self, Input},
    run::{Importer, Job, Run, UpdateEnd},
    store::State,
    zip, Card, Catalogue,
};
use crate::config::Config;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{BufRead, BufReader, Read},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

/// The golden copy's latest publication: its files and their delta files.
pub const PUBLISHES: &str = "https://goldencopy.gleif.org/api/v2/golden-copies/publishes/latest";
/// The mapping files' API: `<kind>-lei/latest` names the newest file of a kind.
pub const MAPPINGS: &str = "https://mapping.gleif.org/api/v2/";
/// The hosts the files come from: a URL the API names on another host is not read.
pub const HOSTS: &[&str] = &["goldencopy.gleif.org", "mapping.gleif.org"];
/// The most bytes read of one archive as it downloads (the level 1 file: 0.5 GB today), and of
/// the CSV file in it (5.2 GB today).
const ARCHIVE_MAX: u64 = 4 << 30;
const CSV_MAX: u64 = 40 << 30;
/// A mapping file is read whole into memory (their server names no length): at most this.
const MAPPING_MAX: u64 = 256 << 20;
/// The most records read of one file (3.5M entities today).
pub const RECORDS_CAP: u64 = 50_000_000;
/// The most bytes one field keeps, and the most fields one record keeps (the level 1 file has
/// 338 columns).
const FIELD_CAP: usize = 2048;
const FIELDS: usize = 400;
/// The most values of one identifier one card keeps (an issuer of many bonds has thousands of
/// ISINs: their count is kept as `isin_count`).
pub const VALUES_CAP: usize = 100;
/// How old the copy read last may be for each delta file.
const DAY: i64 = 86_400;
const WINDOWS: [(&str, i64); 3] = [
    ("LastDay", DAY),
    ("LastWeek", 7 * DAY),
    ("LastMonth", 31 * DAY),
];
/// After this long since the last full import, an update asks for one.
const FULL_EVERY: i64 = 30 * DAY;
/// Registration statuses that are no entity: such a record is no card.
const NOT_AN_ENTITY: [&str; 2] = ["ANNULLED", "DUPLICATE"];

/// The mapping files GLEIF publishes: the scheme an identifier is kept under in a card's
/// `details.ids`, the file's kind in the API, and its column.
pub const MAPPING_FILES: [(&str, &str); 5] = [
    ("bic", "bic"),
    ("isin", "isin"),
    ("mic", "mic"),
    ("opencorporates_id", "oc"),
    ("qcc", "qcc"),
];
/// The level 2 relationship types kept, as GLEIF names them.
pub const RELATIONSHIPS: [&str; 6] = [
    "IS_DIRECTLY_CONSOLIDATED_BY",
    "IS_ULTIMATELY_CONSOLIDATED_BY",
    "IS_INTERNATIONAL_BRANCH_OF",
    "IS_FUND-MANAGED_BY",
    "IS_SUBFUND_OF",
    "IS_FEEDER_TO",
];

/// Where the files come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// GLEIF's own publication.
    Official,
    /// A local directory (`pinakesd catalogue import gleif --from DIR`) holding `lei2.csv` (or
    /// `.csv.zip`) and optionally `rr.csv` and the mapping files `bic`, `isin`, `mic`, `oc` and
    /// `qcc` (`.csv` or `.zip`). An update reads its `lei2` and `rr` as delta files.
    Dir(PathBuf),
}

/// What one run reads.
#[derive(Clone, Debug)]
struct Publish {
    /// The copy's publication time as GLEIF writes it (`2026-12-03 00:00:00`), or a local file's
    /// size and time.
    version: String,
    at: Option<chrono::DateTime<chrono::Utc>>,
    lei2: Input,
    rr: Option<Input>,
    mappings: Vec<(&'static str, Input)>,
}

/// The importer.
pub struct Gleif {
    client: fetch::Client,
    source: Source,
    /// The APIs asked ([`PUBLISHES`], [`MAPPINGS`]; a test's server).
    publishes: String,
    mappings: String,
}
impl Gleif {
    pub fn new(source: Source, contact: &str) -> Result<Self> {
        Ok(Self {
            client: fetch::client(contact, HOSTS)?,
            source,
            publishes: PUBLISHES.into(),
            mappings: MAPPINGS.into(),
        })
    }
    /// The importer of GLEIF's publication as other APIs answer it (a test's server): files
    /// they name are read from their own host too.
    pub fn with_apis(mut self, publishes: &str, mappings: &str) -> Self {
        self.publishes = publishes.into();
        self.mappings = mappings.into();
        self
    }
    /// A file URL the APIs name: on one of [`HOSTS`] or the APIs' own host, over `https` (or
    /// `http` on a loopback address, a test's server).
    fn file_url(&self, value: &Value) -> Result<Input> {
        let bad = || Failure::new("version").at(fetch::host(&self.publishes));
        let url = url::Url::parse(value.as_str().ok_or_else(bad)?).map_err(|_| bad())?;
        let host = url.host_str().unwrap_or_default().to_owned();
        let own = [&self.publishes, &self.mappings]
            .iter()
            .any(|api| url::Url::parse(api).is_ok_and(|a| a.host_str() == Some(host.as_str())));
        if !fetch::allowed(&url) || !(HOSTS.contains(&host.as_str()) || own) {
            anyhow::bail!(Failure::new("url").at(host));
        }
        Ok(Input::Url(url))
    }
    /// A JSON answer of GLEIF's APIs (at most 1 MB).
    async fn api(&self, url: &str) -> Result<Value> {
        let body = self
            .client
            .small(url, 1 << 20)
            .await?
            .ok_or_else(|| Failure::new("not_found").at(fetch::host(url)))?;
        serde_json::from_slice(&body)
            .map_err(|_| Failure::new("version").at(fetch::host(url)).into())
    }
    /// The files of a run: the newest copy's full files (and the mapping files) for a full
    /// import, its delta files covering `since` for an update; `None` for an update when no delta
    /// covers that long.
    async fn publish(
        &self,
        run: Run,
        since: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Option<Publish>> {
        match &self.source {
            Source::Dir(dir) => {
                let file = |stem: &str| {
                    [
                        format!("{stem}.csv"),
                        format!("{stem}.csv.zip"),
                        format!("{stem}.zip"),
                    ]
                    .into_iter()
                    .map(|n| dir.join(n))
                    .find(|p| p.is_file())
                    .map(Input::File)
                };
                let lei2 = file("lei2")
                    .ok_or_else(|| Failure::new("not_found").at(dir.display().to_string()))?;
                let (version, at) = lei2.version(&self.client).await?;
                let mappings = if run == Run::Import {
                    MAPPING_FILES
                        .iter()
                        .filter_map(|(scheme, kind)| file(kind).map(|f| (*scheme, f)))
                        .collect()
                } else {
                    vec![]
                };
                Ok(Some(Publish {
                    version,
                    at,
                    lei2,
                    rr: file("rr"),
                    mappings,
                }))
            }
            Source::Official => {
                let latest = self.api(&self.publishes).await?;
                let data = &latest["data"];
                let version = data["publish_date"]
                    .as_str()
                    .filter(|v| !v.is_empty() && v.len() <= 64)
                    .ok_or_else(|| Failure::new("version").at(fetch::host(&self.publishes)))?
                    .to_owned();
                let at = published_at(&version);
                let (lei2, rr) = if run == Run::Import {
                    (
                        self.file_url(&data["lei2"]["full_file"]["csv"]["url"])?,
                        Some(self.file_url(&data["rr"]["full_file"]["csv"]["url"])?),
                    )
                } else {
                    let Some(window) = window(since, at) else {
                        return Ok(None);
                    };
                    (
                        self.file_url(&data["lei2"]["delta_files"][window]["csv"]["url"])?,
                        Some(self.file_url(&data["rr"]["delta_files"][window]["csv"]["url"])?),
                    )
                };
                let mut mappings = vec![];
                if run == Run::Import {
                    for (scheme, kind) in MAPPING_FILES {
                        let found = self
                            .api(&format!("{}{kind}-lei/latest", self.mappings))
                            .await?;
                        mappings.push((
                            scheme,
                            self.file_url(&found["data"]["attributes"]["downloadLink"])?,
                        ));
                    }
                }
                Ok(Some(Publish {
                    version,
                    at,
                    lei2,
                    rr,
                    mappings,
                }))
            }
        }
    }
    /// The end of a run whose files can't be read as they are (a broken archive, one over a cap,
    /// a file that is no GLEIF file: `archive`, `size`, `schema`): that copy is refused and not
    /// read again. Any other failure (a download that broke off) is the run's own, tried again.
    fn broken(job: &mut Job<'_>, version: &str, error: anyhow::Error) -> anyhow::Error {
        match failure_class(&error) {
            Some(class @ ("archive" | "size" | "schema")) => {
                let shown = super::run::shown_version(&json!(version));
                job.refuse(json!(version), class, format!("copy {shown}"))
            }
            _ => error,
        }
    }
    async fn import_run(&self, job: &mut Job<'_>) -> Result<()> {
        let publish = self
            .publish(Run::Import, None)
            .await?
            .ok_or_else(|| Failure::new("version"))?;
        job.reading(json!(publish.version));
        if job.refused_before(&json!(publish.version)) {
            let shown = super::run::shown_version(&json!(publish.version));
            return Err(job.still_refused(format!("copy {shown}")));
        }
        let mut sink = Sink::new(job, None);
        let (client, handle) = (self.client.clone(), tokio::runtime::Handle::current());
        let files = publish.clone();
        let mut parts = fetch::batches(move |sink| read_full(&files, &client, &handle, sink));
        while let Some(part) = parts.recv().await {
            let part = match part {
                Ok(part) => part,
                Err(error) => return Err(Self::broken(job, &publish.version, error)),
            };
            sink.write(job, part, json!({"version": publish.version}))
                .await?;
        }
        sink.finish(
            job,
            json!({"version": publish.version, "phase": "removing"}),
        )
        .await?;
        self.finished(job, &publish).await
    }
    async fn finished(&self, job: &mut Job<'_>, publish: &Publish) -> Result<()> {
        job.upstream_version(&publish.at.map_or_else(
            || publish.version.clone(),
            |a| a.format("%Y-%m-%d %H:%M").to_string(),
        ))
        .await?;
        let mut position = json!({"version": publish.version});
        if let Some(at) = publish.at {
            position["at"] = json!(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            job.set_upstream_at(at);
        }
        job.set_position(position);
        Ok(())
    }
    async fn update_run(&self, job: &mut Job<'_>, publish: Publish) -> Result<()> {
        job.reading(json!(publish.version));
        if job.refused_before(&json!(publish.version)) {
            let shown = super::run::shown_version(&json!(publish.version));
            return Err(job.still_refused(format!("copy {shown}")));
        }
        let mut sink = Sink::new(job, None);
        let (client, handle) = (self.client.clone(), tokio::runtime::Handle::current());
        let files = publish.clone();
        let mut parts = fetch::batches(move |sink| read_delta(&files, &client, &handle, sink));
        while let Some(part) = parts.recv().await {
            let part = match part {
                Ok(part) => part,
                Err(error) => return Err(Self::broken(job, &publish.version, error)),
            };
            let ids: Vec<String> = part.iter().map(|c| c.source_id.clone()).collect();
            let stored: HashMap<String, Card> = job
                .stored(&ids)
                .await?
                .into_iter()
                .map(|c| (c.source_id.clone(), c))
                .collect();
            let mut write = vec![];
            let mut remove = vec![];
            for card in part {
                match delta_kind(&card) {
                    Delta::Remove => {
                        if stored.contains_key(&card.source_id) {
                            remove.push(card.source_id);
                        }
                    }
                    Delta::Relations => {
                        if let Some(stored) = stored.get(&card.source_id) {
                            write.push(with_relations(stored.clone(), &card));
                        }
                    }
                    Delta::Card => {
                        let id = card.source_id.clone();
                        write.push(carried_over(card, stored.get(&id)));
                    }
                }
            }
            let cursor = json!({"version": publish.version});
            if !remove.is_empty() {
                job.remove(&remove, cursor.clone()).await?;
            }
            sink.write(job, write, cursor).await?;
        }
        // A delta names only what changed: nothing else is removed (no `Sink::finish`).
        self.finished(job, &publish).await
    }
}
/// The time GLEIF writes a publication at (`2026-12-03 00:00:00`, UTC).
fn published_at(version: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::NaiveDateTime::parse_from_str(version, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|t| t.and_utc())
}
/// The delta file that covers the time from `since` (the copy read last) to `at` (the newest):
/// the day's, the week's or the month's; none when the gap is longer or a time is unknown.
fn window(
    since: Option<chrono::DateTime<chrono::Utc>>,
    at: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<&'static str> {
    let gap = (at? - since?).num_seconds();
    WINDOWS
        .iter()
        .find(|(_, span)| (0..=*span).contains(&gap))
        .map(|(name, _)| *name)
}
/// The class of the [`Failure`] an error carries, through anyhow's chain and an I/O error.
fn failure_class(error: &anyhow::Error) -> Option<&'static str> {
    error.chain().find_map(|c| {
        c.downcast_ref::<Failure>()
            .or_else(|| {
                c.downcast_ref::<std::io::Error>()
                    .and_then(|e| e.get_ref())
                    .and_then(|r| r.downcast_ref::<Failure>())
            })
            .map(|f| f.class)
    })
}
/// An I/O error as the run's failure: the [`Failure`] it carries (a download's, the archive's),
/// else `download`.
fn io_failure(error: std::io::Error, at: &str) -> anyhow::Error {
    match error.get_ref().and_then(|r| r.downcast_ref::<Failure>()) {
        Some(failure) => failure.clone().into(),
        None => Failure::new("download").at(at.to_owned()).into(),
    }
}

/// A CSV file of GLEIF's, plain or as the first file of a ZIP archive, from `body`.
fn csv_of(body: Box<dyn Read + Send>, at: &str) -> Result<csv::Reader<Box<dyn BufRead + Send>>> {
    let mut buffered = BufReader::with_capacity(1 << 16, body);
    let zipped = buffered
        .fill_buf()
        .map_err(|e| io_failure(e, at))?
        .starts_with(b"PK\x03\x04");
    let inner: Box<dyn BufRead + Send> = if zipped {
        let (name, data) = zip::first_entry(buffered, CSV_MAX, at)?;
        if !name.to_ascii_lowercase().ends_with(".csv") {
            anyhow::bail!(Failure::new("archive").at(at.to_owned()));
        }
        Box::new(zip::buffered(data))
    } else {
        Box::new(buffered.take(CSV_MAX))
    };
    let mut reader = csv::Reader::new(inner, FIELD_CAP);
    reader.fields(FIELDS);
    Ok(reader)
}
/// Opens `input` as a CSV file (blocking: a download reads through `handle`).
fn open(
    input: &Input,
    client: &fetch::Client,
    handle: &tokio::runtime::Handle,
) -> Result<csv::Reader<Box<dyn BufRead + Send>>> {
    let at = input.at();
    // A local file may be the plain CSV file (5 GB): its own cap; a download is the archive.
    let max = match input {
        Input::File(_) => CSV_MAX,
        Input::Url(_) => ARCHIVE_MAX,
    };
    csv_of(input.open(client, handle, max)?, &at)
}
/// A file's columns by name, from its header record.
pub struct Columns(HashMap<String, usize>);
impl Columns {
    pub fn of(header: &Record) -> Self {
        Self(
            (0..header.len())
                .map(|i| (header.text(i).trim_start_matches('\u{feff}').to_owned(), i))
                .collect(),
        )
    }
    pub fn has(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
    /// The trimmed text of column `name` in `record` (empty when the file has no such column).
    pub fn get(&self, record: &Record, name: &str) -> String {
        self.0
            .get(name)
            .map(|i| record.text(*i).trim().to_owned())
            .unwrap_or_default()
    }
}
/// Every record after the header of a CSV file, to `each` (which says whether to go on); fails
/// `schema` when the header lacks a column of `required`, `size` past [`RECORDS_CAP`].
fn each_record(
    reader: &mut csv::Reader<Box<dyn BufRead + Send>>,
    at: &str,
    required: &[&str],
    mut each: impl FnMut(&Columns, &Record) -> Result<bool>,
) -> Result<()> {
    let mut record = Record::default();
    if !reader
        .next_record(&mut record)
        .map_err(|e| io_failure(e, at))?
    {
        anyhow::bail!(Failure::new("schema").at(at.to_owned()));
    }
    let columns = Columns::of(&record);
    if !required.iter().all(|c| columns.has(c)) {
        anyhow::bail!(Failure::new("schema").at(at.to_owned()));
    }
    let mut read = 0u64;
    while reader
        .next_record(&mut record)
        .map_err(|e| io_failure(e, at))?
    {
        read += 1;
        if read > RECORDS_CAP {
            anyhow::bail!(Failure::new("size").at(at.to_owned()));
        }
        if bulk_stopped() {
            anyhow::bail!(Failure::new("stopped").at(at.to_owned()));
        }
        // An empty line at the end is no record.
        if record.len() <= 1 && record.bytes(0).is_empty() {
            continue;
        }
        if !each(&columns, &record)? {
            break;
        }
    }
    Ok(())
}
/// Whether the run that started this reader is over (`bulk::stopping_with`).
fn bulk_stopped() -> bool {
    super::bulk::thread_stop().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
}

/// A LEI as 20 bytes, for the maps held in memory.
type Key = [u8; 20];
fn key(lei: &str) -> Option<Key> {
    let lei = crate::lei::lei(lei)?;
    lei.as_bytes().try_into().ok()
}

/// One mapping file held in memory: the values of each LEI (at most [`VALUES_CAP`]) and how many
/// it has, in one arena (the files list a LEI's values together; a LEI listed again later keeps
/// its first run's values and counts the rest).
#[derive(Default)]
pub struct Mapping {
    arena: String,
    by_lei: HashMap<Key, (u32, u32, u32)>,
    last: Option<Key>,
}
impl Mapping {
    /// Add one value of `lei`.
    pub fn add(&mut self, lei: Key, value: &str) {
        let contiguous = self.last == Some(lei);
        match self.by_lei.get_mut(&lei) {
            Some((_, values, count)) => {
                *count += 1;
                if contiguous && (*values as usize) < VALUES_CAP {
                    self.arena.push('\n');
                    self.arena.push_str(value);
                    *values += 1;
                }
            }
            None => {
                // Each LEI's values start on a line of their own.
                if !self.arena.is_empty() {
                    self.arena.push('\n');
                }
                let start = u32::try_from(self.arena.len()).unwrap_or(u32::MAX);
                if start == u32::MAX {
                    return;
                }
                self.arena.push_str(value);
                self.by_lei.insert(lei, (start, 1, 1));
            }
        }
        self.last = Some(lei);
    }
    /// The values kept of `lei` and how many it has.
    pub fn get(&self, lei: &Key) -> Option<(Vec<&str>, u32)> {
        let (start, values, count) = *self.by_lei.get(lei)?;
        let rest = &self.arena[start as usize..];
        Some((rest.split('\n').take(values as usize).collect(), count))
    }
    pub fn len(&self) -> usize {
        self.by_lei.len()
    }
    pub fn is_empty(&self) -> bool {
        self.by_lei.is_empty()
    }
}
/// Whether `value` is an identifier a mapping file may give: 1-64 bytes of letters, digits and
/// `_./-:`, the scheme's shape where it has a fixed one.
pub fn mapped_value(scheme: &str, value: &str) -> bool {
    let plain = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./-:".contains(&b));
    plain
        && match scheme {
            "isin" => {
                value.len() == 12
                    && value[..2].bytes().all(|b| b.is_ascii_uppercase())
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            }
            "bic" => {
                matches!(value.len(), 8 | 11)
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            }
            "mic" => value.len() == 4 && value.bytes().all(|b| b.is_ascii_alphanumeric()),
            _ => true,
        }
}
/// Read one mapping file (`LEI,<value>` records) into a [`Mapping`].
fn read_mapping(
    scheme: &str,
    input: &Input,
    client: &fetch::Client,
    handle: &tokio::runtime::Handle,
) -> Result<Mapping> {
    let at = input.at();
    // Their server names no length (a download needs one): read whole, within a cap.
    let body = handle.block_on(input.read_small(client, MAPPING_MAX))?;
    let mut reader = csv_of(Box::new(std::io::Cursor::new(body)), &at)?;
    let mut mapping = Mapping::default();
    each_record(&mut reader, &at, &["LEI"], |_, record| {
        let (lei, value) = (record.text(0), record.text(1));
        let value = value.trim();
        if let Some(lei) = key(lei.trim()) {
            if mapped_value(scheme, value) {
                mapping.add(lei, value);
            }
        }
        Ok(true)
    })?;
    Ok(mapping)
}

/// One level 2 relationship record: its child, the parent, its type and whether it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relationship {
    pub child: String,
    pub parent: String,
    pub kind: String,
    pub active: bool,
}
/// The columns of a relationship record.
const RR_START: &str = "Relationship.StartNode.NodeID";
const RR_END: &str = "Relationship.EndNode.NodeID";
const RR_TYPE: &str = "Relationship.RelationshipType";
/// A relationship record, when it is one of LEIs of a kept type: active when its status is
/// `ACTIVE`, its registration neither annulled, a duplicate nor retired, and it is not deleted.
pub fn relationship(columns: &Columns, record: &Record) -> Option<Relationship> {
    let get = |name: &str| columns.get(record, name);
    let kind = get(RR_TYPE);
    if !RELATIONSHIPS.contains(&kind.as_str())
        || get("Relationship.StartNode.NodeIDType") != "LEI"
        || get("Relationship.EndNode.NodeIDType") != "LEI"
    {
        return None;
    }
    let child = crate::lei::lei(&get(RR_START))?;
    let parent = crate::lei::lei(&get(RR_END))?;
    let registration = get("Registration.RegistrationStatus");
    let active = get("Relationship.RelationshipStatus") == "ACTIVE"
        && !matches!(registration.as_str(), "ANNULLED" | "DUPLICATE" | "RETIRED")
        && get("DeletedAt").is_empty()
        && child != parent;
    Some(Relationship {
        child,
        parent,
        kind,
        active,
    })
}
/// The relationships of a file, compact (the level 2 file has half a million): each child's
/// active ones as (type, parent), at most [`VALUES_CAP`] of a type, and the types each child's
/// records name at all (a delta's word on them, active or not) as bits of [`RELATIONSHIPS`].
#[derive(Default)]
pub struct Relations {
    active: HashMap<Key, Vec<(u8, Key)>>,
    named: HashMap<Key, u8>,
}
impl Relations {
    pub fn add(&mut self, r: Relationship) {
        let (Some(child), Some(parent)) = (key(&r.child), key(&r.parent)) else {
            return;
        };
        let Some(kind) = RELATIONSHIPS.iter().position(|k| *k == r.kind) else {
            return;
        };
        let kind = kind as u8;
        *self.named.entry(child).or_default() |= 1 << kind;
        if r.active {
            let of_child = self.active.entry(child).or_default();
            if !of_child.contains(&(kind, parent))
                && of_child.iter().filter(|(k, _)| *k == kind).count() < VALUES_CAP
            {
                of_child.push((kind, parent));
            }
        }
    }
    /// The active relationships of `lei`, as a card keeps them (each type's parents in order).
    pub fn of(&self, lei: &Key) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (kind, parent) in self.active.get(lei).into_iter().flatten() {
            out.entry(RELATIONSHIPS[usize::from(*kind)].to_owned())
                .or_default()
                .push(String::from_utf8_lossy(parent).into_owned());
        }
        for parents in out.values_mut() {
            parents.sort();
        }
        out
    }
    /// The types the file's records name for `lei`.
    pub fn named(&self, lei: &Key) -> Vec<String> {
        let bits = self.named.get(lei).copied().unwrap_or(0);
        RELATIONSHIPS
            .iter()
            .enumerate()
            .filter(|(i, _)| bits & (1 << i) != 0)
            .map(|(_, k)| (*k).to_owned())
            .collect()
    }
    /// Every child the file names.
    pub fn children(&self) -> impl Iterator<Item = &Key> {
        self.named.keys()
    }
}
fn read_relations(
    input: &Input,
    client: &fetch::Client,
    handle: &tokio::runtime::Handle,
) -> Result<Relations> {
    let at = input.at();
    let mut reader = open(input, client, handle)?;
    let mut relations = Relations::default();
    each_record(
        &mut reader,
        &at,
        &[RR_START, RR_END, RR_TYPE],
        |columns, record| {
            if let Some(r) = relationship(columns, record) {
                relations.add(r);
            }
            Ok(true)
        },
    )?;
    Ok(relations)
}

/// What a card keeps beside its record: identifiers from the mapping files (each scheme's
/// values), how many ISINs the entity has, and its relationships by type.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extra {
    pub ids: BTreeMap<String, Vec<String>>,
    pub isin_count: u64,
    pub relations: BTreeMap<String, Vec<String>>,
}
impl Extra {
    /// What a stored card's details hold of it.
    pub fn of_details(details: &Map<String, Value>) -> Self {
        let strings = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        };
        let ids = details
            .get("ids")
            .and_then(Value::as_object)
            .map(|ids| {
                MAPPING_FILES
                    .iter()
                    .filter_map(|(scheme, _)| {
                        let values = strings(ids.get(*scheme)?);
                        (!values.is_empty()).then(|| ((*scheme).to_owned(), values))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let relations = details
            .get("relations")
            .and_then(Value::as_object)
            .map(|r| {
                r.iter()
                    .filter(|(k, _)| RELATIONSHIPS.contains(&k.as_str()))
                    .map(|(k, v)| (k.clone(), strings(v)))
                    .filter(|(_, v)| !v.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            ids,
            isin_count: details
                .get("isin_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            relations,
        }
    }
}

/// The columns of a level 1 record a card reads.
pub mod col {
    pub const LEI: &str = "LEI";
    pub const NAME: &str = "Entity.LegalName";
    pub const STATUS: &str = "Registration.RegistrationStatus";
}
/// A card of a level 1 record and what is kept beside it; `None` for a record that is no
/// entity (annulled, a duplicate), has no valid LEI or no usable name.
pub fn card(columns: &Columns, record: &Record, extra: &Extra) -> Option<Card> {
    card_of(&|name: &str| columns.get(record, name), extra)
}
/// [`card`] of a record read through `get` (a column's trimmed text, empty when missing).
fn card_of(get: &dyn Fn(&str) -> String, extra: &Extra) -> Option<Card> {
    let lei = crate::lei::lei(&get(col::LEI))?;
    let registration = get(col::STATUS);
    if NOT_AN_ENTITY.contains(&registration.as_str()) {
        return None;
    }
    let name = get(col::NAME);
    if !super::usable_name(&name) {
        return None;
    }
    let mut other_names = vec![];
    for n in 1..=5 {
        for kind in [
            "Entity.OtherEntityNames.OtherEntityName",
            "Entity.TransliteratedOtherEntityNames.TransliteratedOtherEntityName",
        ] {
            let other = get(&format!("{kind}.{n}"));
            if !other.is_empty() && other != name && !other_names.contains(&other) {
                other_names.push(other);
            }
        }
    }
    let date = |name: &str| get(name).chars().take(10).collect::<String>();
    let mut street = vec![get("Entity.LegalAddress.FirstAddressLine")];
    for n in 1..=3 {
        street.push(get(&format!(
            "Entity.LegalAddress.AdditionalAddressLine.{n}"
        )));
    }
    let street: Vec<String> = street.into_iter().filter(|s| !s.is_empty()).collect();
    let (city, country) = (
        get("Entity.LegalAddress.City"),
        get("Entity.LegalAddress.Country"),
    );
    let entity_status = get("Entity.EntityStatus");
    let legal_form = Some(get("Entity.LegalForm.EntityLegalFormCode"))
        .filter(|f| !f.is_empty() && f != "8888")
        .unwrap_or_else(|| get("Entity.LegalForm.OtherLegalForm"));
    let authority = Some(get("Entity.RegistrationAuthority.RegistrationAuthorityID"))
        .filter(|a| !a.is_empty() && a != "RA888888")
        .unwrap_or_else(|| get("Entity.RegistrationAuthority.OtherRegistrationAuthorityID"));
    let registered_as = get("Entity.RegistrationAuthority.RegistrationAuthorityEntityID");
    // The facts the `gleif` source shows, under its names.
    let mut facts = Map::new();
    let mut fact = |k: &str, v: String| {
        if !v.is_empty() {
            facts.insert(k.into(), Value::String(v));
        }
    };
    fact("lei", lei.clone());
    fact("jurisdiction", get("Entity.LegalJurisdiction"));
    fact("legal_form", legal_form.clone());
    fact("entity_status", entity_status.clone());
    fact("registration_status", registration.clone());
    fact("registered_as", registered_as.clone());
    fact("registered_at", authority.clone());
    fact(
        "bic",
        extra
            .ids
            .get("bic")
            .map(|v| v.join("; "))
            .unwrap_or_default(),
    );
    fact(
        "opencorporates",
        extra
            .ids
            .get("opencorporates_id")
            .and_then(|v| v.first().cloned())
            .unwrap_or_default(),
    );
    fact("last_update", date("Registration.LastUpdateDate"));
    fact(
        "page_url",
        format!("https://search.gleif.org/#/record/{lei}"),
    );
    let mut address = Map::new();
    for (k, v) in [
        ("street", street.join(", ")),
        ("postcode", get("Entity.LegalAddress.PostalCode")),
        ("city", city.clone()),
        ("country_code", country.to_ascii_lowercase()),
    ] {
        if !v.is_empty() {
            address.insert(k.into(), Value::String(v));
        }
    }
    let mut shown = Map::new();
    shown.insert("site".into(), json!("GLEIF"));
    shown.insert("facts".into(), Value::Object(facts));
    if !address.is_empty() {
        shown.insert("address".into(), Value::Object(address));
    }
    let mut details = Map::new();
    details.insert("card".into(), Value::Object(shown));
    let mut put = |k: &str, v: String| {
        if !v.is_empty() {
            details.insert(k.into(), Value::String(v));
        }
    };
    put("legal_region", get("Entity.LegalAddress.Region"));
    put("category", get("Entity.EntityCategory"));
    put("sub_category", get("Entity.EntitySubCategory"));
    put("created", date("Entity.EntityCreationDate"));
    put("expired", date("Entity.EntityExpirationDate"));
    put("expiration_reason", get("Entity.EntityExpirationReason"));
    put(
        "initial_registration",
        date("Registration.InitialRegistrationDate"),
    );
    put("next_renewal", date("Registration.NextRenewalDate"));
    put("managing_lou", get("Registration.ManagingLOU"));
    put("validation_sources", get("Registration.ValidationSources"));
    put("conformity", get("ConformityFlag"));
    let mut headquarters = Map::new();
    for (k, v) in [
        ("city", get("Entity.HeadquartersAddress.City")),
        ("region", get("Entity.HeadquartersAddress.Region")),
        (
            "country_code",
            get("Entity.HeadquartersAddress.Country").to_ascii_lowercase(),
        ),
    ] {
        if !v.is_empty() {
            headquarters.insert(k.into(), Value::String(v));
        }
    }
    if !headquarters.is_empty() {
        details.insert("headquarters".into(), Value::Object(headquarters));
    }
    let associated = crate::lei::lei(&get("Entity.AssociatedEntity.AssociatedLEI"));
    if let Some(associated) = associated {
        details.insert(
            "associated".into(),
            json!({"type": get("Entity.AssociatedEntity.type"), "lei": associated}),
        );
    }
    let successors: Vec<String> = (1..=5)
        .filter_map(|n| crate::lei::lei(&get(&format!("Entity.SuccessorEntity.{n}.SuccessorLEI"))))
        .collect();
    if !successors.is_empty() {
        details.insert("successors".into(), json!(successors));
    }
    let relations: Map<String, Value> = extra
        .relations
        .iter()
        .filter(|(k, v)| RELATIONSHIPS.contains(&k.as_str()) && !v.is_empty())
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    if !relations.is_empty() {
        details.insert("relations".into(), Value::Object(relations));
    }
    // Identifiers of the entity elsewhere: the register that holds it and its number there (and
    // the one that validated it, when another), then the mapping files'.
    let mut ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut id = |scheme: &str, v: String| {
        if !v.is_empty() && v.len() <= 256 {
            ids.entry(scheme.to_owned()).or_default().push(v);
        }
    };
    id("registration_authority_id", authority.clone());
    id("registration_authority_entity_id", registered_as.clone());
    let validation = (
        Some(get(
            "Registration.ValidationAuthority.ValidationAuthorityID",
        ))
        .filter(|a| !a.is_empty() && a != "RA888888")
        .unwrap_or_else(|| get("Registration.ValidationAuthority.OtherValidationAuthorityID")),
        get("Registration.ValidationAuthority.ValidationAuthorityEntityID"),
    );
    if validation != (authority.clone(), registered_as.clone()) {
        id("validation_authority_id", validation.0);
        id("validation_authority_entity_id", validation.1);
    }
    for n in 1..=5 {
        let at = format!("Registration.OtherValidationAuthorities.OtherValidationAuthority.{n}.");
        let authority = Some(get(&format!("{at}ValidationAuthorityID")))
            .filter(|a| !a.is_empty() && a != "RA888888")
            .unwrap_or_else(|| get(&format!("{at}OtherValidationAuthorityID")));
        id("other_validation_authority_id", authority);
        id(
            "other_validation_authority_entity_id",
            get(&format!("{at}ValidationAuthorityEntityID")),
        );
    }
    for (scheme, values) in &extra.ids {
        for v in values.iter().take(VALUES_CAP) {
            id(scheme, v.clone());
        }
    }
    if extra.isin_count > 0 {
        details.insert("isin_count".into(), json!(extra.isin_count));
    }
    let has = |scheme: &str| ids.get(scheme).is_some_and(|v| !v.is_empty());
    // No popularity signal: a listed issuer (ISINs) and a bank or exchange (BIC, MIC) rank
    // above the rest, an entity no longer active or registered below.
    let mut fame = 0.1;
    if has("isin") {
        fame += 0.3;
    }
    if has("bic") || has("mic") {
        fame += 0.2;
    }
    if entity_status != "ACTIVE" || registration != "ISSUED" {
        fame *= 0.5;
    }
    if !ids.is_empty() {
        details.insert("ids".into(), json!(ids));
    }
    fit(&mut details);
    let place = [city, country]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let description = [
        Some(format!("LEI {lei}")),
        (!place.is_empty()).then_some(place),
        (!entity_status.is_empty()).then(|| entity_status.to_lowercase()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    Some(Card {
        source: String::new(),
        source_id: lei.clone(),
        uri: crate::lei::page(&lei),
        r#type: "Organization".into(),
        name,
        other_names,
        description: Some(description),
        labels: vec![],
        keys: vec![format!("lei:{lei}")],
        related_uris: vec![],
        point: None,
        fame,
        details,
    })
}
/// `details` within the table's cap: ISINs dropped from the end (their count stays), then the
/// other mapped values, until it fits.
fn fit(details: &mut Map<String, Value>) {
    let len = |d: &Map<String, Value>| super::jsonb_text_len(&Value::Object(d.clone()));
    let cap = super::DETAILS_CAP - 64;
    for scheme in ["isin", "bic", "opencorporates_id", "qcc", "mic"] {
        while len(details) > cap {
            let Some(values) = details
                .get_mut("ids")
                .and_then(|ids| ids.get_mut(scheme))
                .and_then(Value::as_array_mut)
            else {
                break;
            };
            if values.pop().is_none() {
                break;
            }
        }
    }
    if len(details) > cap {
        details.remove("ids");
        details.remove("relations");
    }
}

/// What a card an update's reader hands over says: a card, a record that is no entity now (its
/// card goes), or only relationships for an entity whose record did not change.
#[derive(Debug, PartialEq, Eq)]
enum Delta {
    Card,
    Remove,
    Relations,
}
/// The marks a delta's reader puts on what is no card: `details.delta` is `remove` or
/// `relations`, and `details.relations_named` lists the relationship types the delta named for
/// the entity. Both are taken off before a card is written.
const DELTA: &str = "delta";
const NAMED: &str = "relations_named";
fn delta_kind(card: &Card) -> Delta {
    match card.details.get(DELTA).and_then(Value::as_str) {
        Some("remove") => Delta::Remove,
        Some("relations") => Delta::Relations,
        _ => Delta::Card,
    }
}
fn marked(lei: &str, kind: &str, relations: &Relations) -> Card {
    let mut details = Map::new();
    details.insert(DELTA.into(), json!(kind));
    if let Some(k) = key(lei) {
        details.insert(NAMED.into(), json!(relations.named(&k)));
        details.insert("relations".into(), json!(relations.of(&k)));
    }
    Card {
        source_id: lei.to_owned(),
        details,
        ..Card::default()
    }
}
/// The relationships of `stored`, with the types the delta's `update` names replaced by its own.
fn merged_relations(stored: &Map<String, Value>, update: &Map<String, Value>) -> Extra {
    let named: BTreeSet<String> = update
        .get(NAMED)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let mut extra = Extra::of_details(stored);
    let from_delta = Extra::of_details(update).relations;
    extra.relations.retain(|k, _| !named.contains(k));
    extra.relations.extend(from_delta);
    extra
}
/// A stored card with the relationships a delta names for it (its record did not change). Its
/// link is the page its root names again (a stored card holds the root `lei:<LEI>`).
fn with_relations(mut stored: Card, update: &Card) -> Card {
    stored.uri = crate::lei::page(&stored.source_id);
    let extra = merged_relations(&stored.details, &update.details);
    let relations: Map<String, Value> = extra
        .relations
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    if relations.is_empty() {
        stored.details.remove("relations");
    } else {
        stored
            .details
            .insert("relations".into(), Value::Object(relations));
    }
    fit(&mut stored.details);
    stored
}
/// A card of a delta's record, with what the delta does not hold carried over from its stored
/// card: the mapped identifiers (and so the facts and fame they give), and the relationships of
/// the types the delta does not name. The reader built it from the record and the delta's
/// relationships; it is built again here with the carried-over parts.
fn carried_over(mut card: Card, stored: Option<&Card>) -> Card {
    let record = card.details.remove("record");
    let rebuilt = stored.and_then(|stored| {
        let mut extra = merged_relations(&stored.details, &card.details);
        let stored_extra = Extra::of_details(&stored.details);
        extra.ids = stored_extra.ids;
        extra.isin_count = stored_extra.isin_count;
        let record = record.as_ref()?.as_object()?;
        card_of(
            &|name: &str| {
                record
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            },
            &extra,
        )
    });
    let mut card = rebuilt.unwrap_or(card);
    card.details.remove(NAMED);
    card
}
/// The level 1 columns a card reads, kept by a delta's reader for [`rebuild`].
fn record_values(columns: &Columns, record: &Record) -> Map<String, Value> {
    columns
        .0
        .iter()
        .filter_map(|(name, i)| {
            let v = record.text(*i);
            let v = v.trim();
            (!v.is_empty()
                && READ_PREFIXES.iter().any(|p| name.starts_with(p))
                && !SKIPPED.iter().any(|s| name.contains(s)))
            .then(|| (name.clone(), Value::String(v.to_owned())))
        })
        .collect()
}
/// The column families a card reads, and those it does not within them.
const READ_PREFIXES: [&str; 4] = ["LEI", "Entity.", "Registration.", "ConformityFlag"];
const SKIPPED: [&str; 2] = ["LegalEntityEvents", "OtherAddresses"];

/// A full import's reading: the relationships and mapping files into memory, then the level 1
/// file's cards in parts.
fn read_full(
    files: &Publish,
    client: &fetch::Client,
    handle: &tokio::runtime::Handle,
    sink: &mut dyn FnMut(Vec<Card>) -> bool,
) -> Result<()> {
    let relations = match &files.rr {
        Some(rr) => read_relations(rr, client, handle)?,
        None => Relations::default(),
    };
    let mut mappings = vec![];
    for (scheme, input) in &files.mappings {
        let mapping = read_mapping(scheme, input, client, handle)?;
        tracing::info!(
            catalogue = "gleif",
            scheme,
            leis = mapping.len(),
            "mapping file read"
        );
        mappings.push((*scheme, mapping));
    }
    let at = files.lei2.at();
    let mut reader = open(&files.lei2, client, handle)?;
    let mut part = Vec::with_capacity(fetch::PART);
    let mut going = true;
    each_record(
        &mut reader,
        &at,
        &[col::LEI, col::NAME, col::STATUS],
        |columns, record| {
            let Some(lei) = key(&columns.get(record, col::LEI)) else {
                return Ok(true);
            };
            let mut extra = Extra {
                relations: relations.of(&lei),
                ..Extra::default()
            };
            for (scheme, mapping) in &mappings {
                if let Some((values, count)) = mapping.get(&lei) {
                    extra.ids.insert(
                        (*scheme).to_owned(),
                        values.into_iter().map(str::to_owned).collect(),
                    );
                    if *scheme == "isin" {
                        extra.isin_count = u64::from(count);
                    }
                }
            }
            if let Some(card) = card(columns, record, &extra) {
                part.push(card);
            }
            if part.len() >= fetch::PART {
                going = sink(std::mem::take(&mut part));
            }
            Ok(going)
        },
    )?;
    if going && !part.is_empty() {
        sink(part);
    }
    Ok(())
}
/// An update's reading: the delta's relationships into memory, then its level 1 records as
/// cards (each with its record kept for [`carried_over`]), records that are no entity marked to
/// go, and last the entities whose relationships alone changed, marked so.
fn read_delta(
    files: &Publish,
    client: &fetch::Client,
    handle: &tokio::runtime::Handle,
    sink: &mut dyn FnMut(Vec<Card>) -> bool,
) -> Result<()> {
    let relations = match &files.rr {
        Some(rr) => read_relations(rr, client, handle)?,
        None => Relations::default(),
    };
    let at = files.lei2.at();
    let mut reader = open(&files.lei2, client, handle)?;
    let mut part = Vec::with_capacity(fetch::PART);
    let mut going = true;
    let mut seen: BTreeSet<Key> = BTreeSet::new();
    each_record(
        &mut reader,
        &at,
        &[col::LEI, col::NAME, col::STATUS],
        |columns, record| {
            let lei_text = columns.get(record, col::LEI);
            let Some(lei) = key(&lei_text) else {
                return Ok(true);
            };
            let lei_text = String::from_utf8_lossy(&lei).into_owned();
            seen.insert(lei);
            let extra = Extra {
                relations: relations.of(&lei),
                ..Extra::default()
            };
            match card(columns, record, &extra) {
                Some(mut card) => {
                    card.details
                        .insert(NAMED.into(), json!(relations.named(&lei)));
                    card.details.insert(
                        "record".into(),
                        Value::Object(record_values(columns, record)),
                    );
                    // What the merge reads; the written card is built again without them.
                    part.push(card);
                }
                None => part.push(marked(&lei_text, "remove", &relations)),
            }
            if part.len() >= fetch::PART {
                going = sink(std::mem::take(&mut part));
            }
            Ok(going)
        },
    )?;
    if !going {
        return Ok(());
    }
    let mut only: Vec<&Key> = relations
        .children()
        .filter(|k| !seen.contains(*k))
        .collect();
    only.sort();
    for lei in only {
        part.push(marked(
            &String::from_utf8_lossy(lei),
            "relations",
            &relations,
        ));
        if part.len() >= fetch::PART && !sink(std::mem::take(&mut part)) {
            return Ok(());
        }
    }
    if !part.is_empty() {
        sink(part);
    }
    Ok(())
}

#[async_trait]
impl Importer for Gleif {
    fn catalogue(&self) -> Catalogue {
        Catalogue::Gleif
    }
    fn source(&self) -> Option<String> {
        match &self.source {
            Source::Official => None,
            Source::Dir(dir) => Some(dir.display().to_string()),
        }
    }
    /// Nothing is written to disk: the files stream (a mapping file is held in memory).
    fn disk_need(&self, _run: Run, _state: &State) -> u64 {
        0
    }
    fn update_every(&self) -> Duration {
        UPDATE_EVERY
    }
    async fn import(&self, job: &mut Job<'_>) -> Result<()> {
        self.import_run(job).await
    }
    /// The delta of the newest copy that covers the time since the copy read last; a full
    /// import instead when one was asked for, a month after the last full import, or when no
    /// delta covers the gap. A copy read already is not read again.
    async fn update(&self, job: &mut Job<'_>) -> Result<UpdateEnd> {
        if job.state().import_requested.is_some() {
            return Ok(UpdateEnd::NeedsImport(super::run::REQUESTED));
        }
        let last_full = job.state().last_import_at;
        if self.source == Source::Official
            && last_full.is_none_or(|at| (chrono::Utc::now() - at).num_seconds() > FULL_EVERY)
        {
            return Ok(UpdateEnd::NeedsImport(
                "a month since the last full import (its mapping files and relationships)",
            ));
        }
        let position = job.position().cloned().unwrap_or(Value::Null);
        let since = position["at"]
            .as_str()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&chrono::Utc));
        // The newest version first: one read already ends the update at once.
        let newest = match &self.source {
            Source::Official => {
                let latest = self.api(&self.publishes).await?;
                latest["data"]["publish_date"].as_str().map(str::to_owned)
            }
            Source::Dir(_) => None,
        };
        if newest.is_some() && newest.as_deref() == position["version"].as_str() {
            return Ok(UpdateEnd::Done);
        }
        let Some(publish) = self.publish(Run::Update, since).await? else {
            return Ok(UpdateEnd::NeedsImport(
                "the copy read last is older than GLEIF's longest delta (a month)",
            ));
        };
        if position["version"].as_str() == Some(publish.version.as_str()) {
            return Ok(UpdateEnd::Done);
        }
        self.update_run(job, publish).await?;
        Ok(UpdateEnd::Done)
    }
}

/// The importer `pinakesd` runs; none without the operator's contact (`http.contact`).
pub fn importer(config: &Config) -> Option<Arc<dyn Importer>> {
    if config.egress.contact.is_empty() {
        if config.catalogues.enabled(Catalogue::Gleif) {
            tracing::warn!(
                catalogue = "gleif",
                "the GLEIF importer starts only with http.contact set (its files are asked for with the operator's contact)"
            );
        }
        return None;
    }
    match Gleif::new(Source::Official, &config.egress.contact) {
        Ok(importer) => Some(Arc::new(importer)),
        Err(error) => {
            tracing::warn!(catalogue = "gleif", error = %crate::resolver::error_class(&error), "the GLEIF importer did not start");
            None
        }
    }
}
/// How often an update runs: GLEIF publishes three copies a day, and the day's delta covers 24
/// hours.
pub const UPDATE_EVERY: Duration = Duration::from_secs(8 * 3600);

#[cfg(test)]
mod tests {
    use super::*;

    fn lei(text: &str) -> Key {
        key(text).unwrap()
    }

    #[test]
    fn a_mapping_keeps_each_leis_own_values() {
        let (a, b, c) = (
            lei("1VUV7VQFKUOQSJ21A208"),
            lei("0W2PZJM8XOY22M4GG883"),
            lei("097900BIIX0000168239"),
        );
        let mut mapping = Mapping::default();
        mapping.add(a, "fr/304187701");
        mapping.add(b, "de/HRB1");
        mapping.add(b, "de/HRB2");
        mapping.add(c, "sk/00604054");
        // Listed again later: counted, its values as first listed.
        mapping.add(a, "fr/1");
        assert_eq!(mapping.get(&a), Some((vec!["fr/304187701"], 2)));
        assert_eq!(mapping.get(&b), Some((vec!["de/HRB1", "de/HRB2"], 2)));
        assert_eq!(mapping.get(&c), Some((vec!["sk/00604054"], 1)));
        assert_eq!(mapping.len(), 3);
    }

    #[test]
    fn relations_keep_each_type_and_what_a_file_names() {
        let mut relations = Relations::default();
        let child = "0292002717G4T0CH6E65";
        for (parent, kind, active) in [
            (
                "029200370B2O2ZA1C754",
                "IS_ULTIMATELY_CONSOLIDATED_BY",
                true,
            ),
            (
                "029200370B2O2ZA1C754",
                "IS_ULTIMATELY_CONSOLIDATED_BY",
                true,
            ),
            ("1VUV7VQFKUOQSJ21A208", "IS_DIRECTLY_CONSOLIDATED_BY", false),
            ("1VUV7VQFKUOQSJ21A208", "NOT_A_TYPE", true),
        ] {
            relations.add(Relationship {
                child: child.into(),
                parent: parent.into(),
                kind: kind.into(),
                active,
            });
        }
        let of = relations.of(&lei(child));
        assert_eq!(
            of,
            BTreeMap::from([(
                "IS_ULTIMATELY_CONSOLIDATED_BY".to_owned(),
                vec!["029200370B2O2ZA1C754".to_owned()]
            )])
        );
        assert_eq!(
            relations.named(&lei(child)),
            [
                "IS_DIRECTLY_CONSOLIDATED_BY",
                "IS_ULTIMATELY_CONSOLIDATED_BY"
            ]
        );
        assert_eq!(relations.children().count(), 1);
    }
}
