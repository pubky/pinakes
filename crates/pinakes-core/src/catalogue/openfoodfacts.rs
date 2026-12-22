//! The Open Food Facts catalogue: one card per product on Open Food Facts (food; ODbL 1.0), from
//! its daily CSV export and its daily delta files.
//!
//! A full import streams the export (`en.openfoodfacts.org.products.csv.gz`, one gzip file of
//! tab-separated lines, 1.6 GB today), with three of the database's taxonomies read first (brands,
//! categories, labels; 6 MB together) for the Wikidata items and food codes they give a tag. An
//! update reads the delta files the database publishes (`data/delta/`, one a day: the products
//! changed that day as JSON documents, one per line) that are newer than what the cards hold.
//! A delta holds no deleted product: a month after the last full import an update asks for one,
//! which removes the cards of products gone since.
//!
//! A card's link is the product's page (`https://world.openfoodfacts.org/product/<code>`, the
//! root the `open_food_facts` source gives it), its key `gtin:<GTIN-13>` (the key the also-on
//! sources give a product's barcode), its facts those the source shows. A product with no name
//! and no brand, or with a barcode that is no number, is no card.
use super::{
    diff::Sink,
    failure::Failure,
    fetch::{self, Input},
    run::{Importer, Job, Run, UpdateEnd},
    store::State,
    Card, Catalogue,
};
use crate::config::Config;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, BufRead, BufReader, Read},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

/// The daily export.
pub const EXPORT: &str =
    "https://static.openfoodfacts.org/data/en.openfoodfacts.org.products.csv.gz";
/// The delta files' list, and where they are.
pub const DELTAS: &str = "https://static.openfoodfacts.org/data/delta/index.txt";
/// The taxonomies read (their JSON form).
pub const TAXONOMIES: &str = "https://static.openfoodfacts.org/data/taxonomies/";
/// The site name a link built from a card shows.
pub const SITE: &str = "Open Food Facts";
/// A product's page: the root the `open_food_facts` source gives a food product.
pub fn page(code: &str) -> String {
    format!("https://world.openfoodfacts.org/product/{code}")
}
/// The host the files come from.
/// The export redirects to the database's S3 bucket.
pub const HOSTS: &[&str] = &[
    "static.openfoodfacts.org",
    "openfoodfacts-ds.s3.eu-west-3.amazonaws.com",
];
/// The most bytes read of the export as it downloads (1.6 GB today), and of the text in it.
const EXPORT_MAX: u64 = 8 << 30;
const TEXT_MAX: u64 = 80 << 30;
/// The most bytes read of one delta file (20 to 60 MB today), and of the text in it.
const DELTA_MAX: u64 = 1 << 30;
const DELTA_TEXT_MAX: u64 = 16 << 30;
/// The most bytes of one taxonomy (5 MB today), and of the delta files' list.
const TAXONOMY_MAX: u64 = 64 << 20;
const INDEX_MAX: u64 = 1 << 20;
/// The most bytes of one line: an export line (a few KB), a delta's product document (24 KB on
/// average). A longer line is skipped.
const LINE_MAX: usize = 4 << 20;
/// The most bytes of one field a card reads.
const FIELD_MAX: usize = 1024;
/// The most records read of one file (4 million products today).
pub const RECORDS_CAP: u64 = 50_000_000;
/// The most values one list of a card keeps (tags, identifiers).
pub const VALUES_CAP: usize = 20;
/// After this long since the last full import, an update asks for one (deltas hold no deleted
/// product).
const FULL_EVERY: i64 = 30 * 86_400;
/// How long before the export's time (when it finished writing) its data may have been taken:
/// the deltas of that time are read after a full import.
const EXPORT_MARGIN: i64 = 86_400;
/// How much a delta may start after the time the cards hold and still cover it.
const SLACK: i64 = 3600;
/// The taxonomies read, by the name of their file.
pub const TAXONOMY_FILES: [&str; 3] = ["brands", "categories", "labels"];
/// The export's columns a card reads, and those it needs.
const REQUIRED: [&str; 3] = ["code", "product_name", "brands"];

/// Where the files come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The database's own files.
    Official,
    /// A local directory (`pinakesd catalogue import openfoodfacts --from DIR`) holding
    /// `products.csv` (or `.csv.gz`) and optionally the taxonomies `brands.json`,
    /// `categories.json` and `labels.json`. An update reads its delta files
    /// (`openfoodfacts_products_<from>_<to>.json.gz`).
    Dir(PathBuf),
}

/// The importer.
pub struct OpenFoodFacts {
    client: fetch::Client,
    source: Source,
    /// The export, the delta list and the taxonomies' base ([`EXPORT`], [`DELTAS`],
    /// [`TAXONOMIES`]; a test's server).
    export: String,
    deltas: String,
    taxonomies: String,
}
impl OpenFoodFacts {
    pub fn new(source: Source, contact: &str) -> Result<Self> {
        Ok(Self {
            client: fetch::client(contact, HOSTS)?,
            source,
            export: EXPORT.into(),
            deltas: DELTAS.into(),
            taxonomies: TAXONOMIES.into(),
        })
    }
    /// The importer of the files as another server holds them (a test's server).
    #[cfg(any(test, feature = "test-util"))]
    pub fn with_files(mut self, export: &str, deltas: &str, taxonomies: &str) -> Self {
        self.export = export.into();
        self.deltas = deltas.into();
        self.taxonomies = taxonomies.into();
        self
    }
    fn url(&self, text: &str) -> Result<Input> {
        let url = fetch::from_url(text)?.ok_or_else(|| Failure::new("url"))?;
        let host = url.host_str().unwrap_or_default().to_owned();
        let own = [&self.export, &self.deltas, &self.taxonomies]
            .iter()
            .any(|f| url::Url::parse(f).is_ok_and(|a| a.host_str() == Some(host.as_str())));
        if !(HOSTS.contains(&host.as_str()) || own) {
            anyhow::bail!(Failure::new("url").at(host));
        }
        Ok(Input::Url(url))
    }
    /// The taxonomies' maps of a tag to its identifiers (an empty one for a file a directory
    /// does not hold).
    async fn taxonomies(&self) -> Result<Taxonomies> {
        let mut tax = Taxonomies::default();
        for name in TAXONOMY_FILES {
            let input = match &self.source {
                Source::Official => Some(self.url(&format!("{}{name}.json", self.taxonomies))?),
                Source::Dir(dir) => Some(dir.join(format!("{name}.json")))
                    .filter(|p| p.is_file())
                    .map(Input::File),
            };
            let Some(input) = input else { continue };
            let body = input.read_small(&self.client, TAXONOMY_MAX).await?;
            let value: Value =
                serde_json::from_slice(&body).map_err(|_| Failure::new("schema").at(input.at()))?;
            tax.add(name, &value);
        }
        Ok(tax)
    }
    /// The export: the official file, or a directory's `products.csv[.gz]`.
    fn export_input(&self) -> Result<Input> {
        match &self.source {
            Source::Official => self.url(&self.export),
            Source::Dir(dir) => ["products.csv", "products.csv.gz"]
                .into_iter()
                .map(|n| dir.join(n))
                .find(|p| p.is_file())
                .map(Input::File)
                .ok_or_else(|| {
                    Failure::new("not_found")
                        .at(dir.display().to_string())
                        .into()
                }),
        }
    }
    /// The delta files newer than `to` (all for `None`), oldest first, and whether they cover
    /// the time since `to`.
    async fn delta_files(
        &self,
        to: Option<i64>,
        export_at: Option<i64>,
    ) -> Result<(Vec<DeltaFile>, bool)> {
        let names: Vec<(String, Input)> = match &self.source {
            Source::Official => {
                let index = self.url(&self.deltas)?;
                let body = index.read_small(&self.client, INDEX_MAX).await?;
                let text = String::from_utf8_lossy(&body);
                let mut names = vec![];
                for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if delta_span(line).is_some() {
                        names.push((line.to_owned(), index.join(line)?));
                    }
                }
                names
            }
            Source::Dir(dir) => {
                let mut names = vec![];
                for entry in std::fs::read_dir(dir)
                    .map_err(|_| Failure::new("not_found").at(dir.display().to_string()))?
                {
                    let path = entry?.path();
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .to_owned();
                    if delta_span(&name).is_some() && path.is_file() {
                        names.push((name, Input::File(path)));
                    }
                }
                names
            }
        };
        let mut files: Vec<DeltaFile> = names
            .into_iter()
            .filter_map(|(name, input)| {
                let (from, until) = delta_span(&name)?;
                Some(DeltaFile {
                    name,
                    from,
                    until,
                    input,
                })
            })
            .filter(|f| to.is_none_or(|to| f.until > to))
            .collect();
        files.sort_by_key(|f| (f.from, f.until));
        files.dedup_by(|a, b| a.name == b.name);
        // Each file starts where the files before it end: a file missing from the list is a gap,
        // unless the export the cards hold covers it (the margin a full import reads again).
        let mut reached = to;
        let mut covered = true;
        for file in &files {
            if reached.is_some_and(|r| file.from > r + SLACK)
                && export_at.is_none_or(|at| file.from > at)
            {
                covered = false;
            }
            reached = Some(reached.map_or(file.until, |r| r.max(file.until)));
        }
        Ok((files, covered))
    }
    /// The end of a run whose file can't be read as it is (a broken gzip stream, one over a
    /// cap, an export without its columns): that file is refused and not read again. Any other
    /// failure (a download that broke off) is the run's own, tried again.
    fn broken(job: &mut Job<'_>, version: &str, what: &str, error: anyhow::Error) -> anyhow::Error {
        match failure_class(&error) {
            Some(class @ ("archive" | "size" | "schema")) => {
                let shown = super::run::shown_version(&json!(version));
                job.refuse(json!(version), class, format!("{what} {shown}"))
            }
            _ => error,
        }
    }
    async fn import_run(&self, job: &mut Job<'_>) -> Result<()> {
        let export = self.export_input()?;
        let (version, at) = export.version(&self.client).await?;
        job.reading(json!(version));
        if job.refused_before(&json!(version)) {
            let shown = super::run::shown_version(&json!(version));
            return Err(job.still_refused(format!("export {shown}")));
        }
        // A full import cut off on another export starts over, in a generation of its own.
        let attempted = job.cursor().and_then(|c| c.get("version")).cloned();
        job.start_over_on_new_version(attempted.as_ref(), &json!(version))
            .await?;
        let tax = Arc::new(self.taxonomies().await?);
        let mut sink = Sink::new(job, None);
        let (client, handle) = (self.client.clone(), tokio::runtime::Handle::current());
        let input = export.clone();
        let mut parts =
            fetch::batches(move |sink| read_export(&input, &client, &handle, &tax, sink));
        while let Some(part) = parts.recv().await {
            let part = match part {
                Ok(part) => part,
                Err(error) => return Err(Self::broken(job, &version, "export", error)),
            };
            sink.write(job, part, json!({"version": version})).await?;
        }
        sink.finish(job, json!({"version": version, "phase": "removing"}))
            .await?;
        let mut position = json!({"version": version});
        if let Some(at) = at {
            job.upstream_version(&at.format("%Y-%m-%d %H:%M").to_string())
                .await?;
            job.set_upstream_at(at);
            position["at"] = json!(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            // The export of a directory says nothing of the deltas: they all follow it.
            if self.source == Source::Official {
                position["to"] = json!(at.timestamp() - EXPORT_MARGIN);
            }
        } else {
            job.upstream_version(&version).await?;
        }
        job.set_position(position);
        Ok(())
    }
    async fn update_run(&self, job: &mut Job<'_>, files: Vec<DeltaFile>) -> Result<()> {
        let mut position = job.position().cloned().unwrap_or_else(|| json!({}));
        // A file refused before is none of `files`: the cards are past it once these are read.
        if let Some(position) = position.as_object_mut() {
            for key in super::run::REFUSAL_KEYS {
                position.remove(key);
            }
        }
        let tax = Arc::new(self.taxonomies().await?);
        for file in files {
            job.reading(json!(file.name));
            let mut sink = Sink::new(job, None);
            let (client, handle) = (self.client.clone(), tokio::runtime::Handle::current());
            let (input, t) = (file.input.clone(), tax.clone());
            let mut parts =
                fetch::batches(move |sink| read_delta(&input, &client, &handle, &t, sink));
            while let Some(part) = parts.recv().await {
                let part = match part {
                    Ok(part) => part,
                    Err(error) => return Err(Self::broken(job, &file.name, "delta", error)),
                };
                let gone: Vec<String> = part
                    .iter()
                    .filter(|c| c.details.get(REMOVE).is_some())
                    .map(|c| c.source_id.clone())
                    .collect();
                let stored: Vec<String> = job
                    .stored(&gone)
                    .await?
                    .into_iter()
                    .map(|c| c.source_id)
                    .collect();
                let cursor = json!({"version": file.name});
                if !stored.is_empty() {
                    job.remove(&stored, cursor.clone()).await?;
                }
                let write: Vec<Card> = part
                    .into_iter()
                    .filter(|c| c.details.get(REMOVE).is_none())
                    .collect();
                sink.write(job, write, cursor).await?;
            }
            // Each file is done once its cards are written: the next update starts after it.
            position["to"] = json!(file.until);
            if let Some(at) = chrono::DateTime::from_timestamp(file.until, 0) {
                job.set_upstream_at(at);
                job.upstream_version(&at.format("%Y-%m-%d %H:%M").to_string())
                    .await?;
            }
            job.set_position(position.clone());
        }
        Ok(())
    }
}

/// One delta file: its name, the times (Unix seconds) its changes span, and where it is.
#[derive(Clone, Debug)]
struct DeltaFile {
    name: String,
    from: i64,
    until: i64,
    input: Input,
}
/// The span a delta file's name gives (`openfoodfacts_products_<from>_<to>.json.gz`).
pub fn delta_span(name: &str) -> Option<(i64, i64)> {
    let rest = name.strip_prefix("openfoodfacts_products_")?;
    let rest = rest
        .strip_suffix(".json.gz")
        .or_else(|| rest.strip_suffix(".json"))?;
    let (from, until) = rest.split_once('_')?;
    let all_digits =
        |s: &str| !s.is_empty() && s.len() <= 12 && s.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(from) || !all_digits(until) {
        return None;
    }
    let (from, until) = (from.parse().ok()?, until.parse().ok()?);
    (from < until).then_some((from, until))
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
/// An I/O error as the run's failure: the [`Failure`] it carries (a download's), a broken gzip
/// stream as `archive`, else `download`.
fn io_failure(error: io::Error, at: &str) -> anyhow::Error {
    match error.get_ref().and_then(|r| r.downcast_ref::<Failure>()) {
        Some(failure) => failure.clone().into(),
        None if matches!(
            error.kind(),
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
        ) =>
        {
            Failure::new("archive").at(at.to_owned()).into()
        }
        None => Failure::new("download").at(at.to_owned()).into(),
    }
}
/// A file's text, through gzip when it is a gzip file, at most `text_max` bytes of text.
fn text_of(
    body: Box<dyn Read + Send>,
    text_max: u64,
    at: &str,
    need_gzip: bool,
) -> Result<Box<dyn BufRead + Send>> {
    let mut buffered = BufReader::with_capacity(1 << 16, body);
    let gzipped = buffered
        .fill_buf()
        .map_err(|e| io_failure(e, at))?
        .starts_with(&[0x1f, 0x8b]);
    if need_gzip && !gzipped {
        anyhow::bail!(Failure::new("archive").at(at.to_owned()));
    }
    Ok(if gzipped {
        Box::new(BufReader::with_capacity(
            1 << 16,
            fetch::SizeCap {
                inner: flate2::read::MultiGzDecoder::new(buffered),
                left: text_max,
                at: at.to_owned(),
            },
        ))
    } else {
        Box::new(BufReader::new(fetch::SizeCap {
            inner: buffered,
            left: text_max,
            at: at.to_owned(),
        }))
    })
}
/// The next line of `reader` into `line` (without its end), `None` at the end; `Some(false)`
/// for a line longer than [`LINE_MAX`] (its rest is skipped, `line` holds its start).
fn next_line(reader: &mut dyn BufRead, line: &mut Vec<u8>) -> io::Result<Option<bool>> {
    line.clear();
    let mut whole = true;
    let mut any = false;
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(any.then_some(whole));
        }
        any = true;
        let (used, end) = match memchr(b'\n', buf) {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        let take = &buf[..if end { used - 1 } else { used }];
        let room = LINE_MAX.saturating_sub(line.len());
        if take.len() > room {
            whole = false;
        }
        line.extend_from_slice(&take[..take.len().min(room)]);
        reader.consume(used);
        if end {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(whole));
        }
    }
}
fn memchr(needle: u8, haystack: &[u8]) -> Option<usize> {
    haystack.iter().position(|&b| b == needle)
}
/// Whether the run that started this reader is over (`bulk::stopping_with`).
fn bulk_stopped() -> bool {
    super::bulk::thread_stop().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
}

/// A category's Wikidata item, CIQUAL food code and AGRIBALYSE food code.
type CategoryIds = (Option<String>, Option<String>, Option<String>);
/// The identifiers the taxonomies give a tag: a brand's, a category's and a label's Wikidata
/// item, and a category's food codes in the French food composition table (CIQUAL) and the
/// AGRIBALYSE environmental database.
#[derive(Debug, Default)]
pub struct Taxonomies {
    brands: HashMap<String, String>,
    categories: HashMap<String, CategoryIds>,
    labels: HashMap<String, String>,
}
impl Taxonomies {
    /// Adds a taxonomy file's entries (`{"<tag>": {"wikidata": {"en": "Q…"}, …}}`).
    pub fn add(&mut self, name: &str, file: &Value) {
        let Some(entries) = file.as_object() else {
            return;
        };
        let en = |entry: &Value, k: &str| -> Option<String> {
            entry[k]["en"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty() && v.len() <= 64)
                .map(str::to_owned)
        };
        for (tag, entry) in entries {
            let wikidata = en(entry, "wikidata")
                .and_then(|q| crate::hubs::key::wikidata(&q))
                .map(|k| k.trim_start_matches("wikidata:").to_owned());
            match name {
                "brands" => {
                    if let Some(q) = wikidata {
                        self.brands.insert(brand_tag(tag), q);
                    }
                }
                "labels" => {
                    if let Some(q) = wikidata {
                        self.labels.insert(tag.to_ascii_lowercase(), q);
                    }
                }
                "categories" => {
                    let code = |k: &str| {
                        en(entry, k).filter(|c| c.bytes().all(|b| b.is_ascii_alphanumeric()))
                    };
                    let ids = (
                        wikidata,
                        code("ciqual_food_code"),
                        code("agribalyse_food_code"),
                    );
                    if ids != (None, None, None) {
                        self.categories.insert(tag.to_ascii_lowercase(), ids);
                    }
                }
                _ => {}
            }
        }
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn len(&self) -> usize {
        self.brands.len() + self.categories.len() + self.labels.len()
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
/// A brand tag as the brands taxonomy and the products write it alike: lower case, without the
/// `xx:` of a tag in no language, spaces and `_` as `-`.
fn brand_tag(tag: &str) -> String {
    let tag = tag.trim().to_lowercase();
    let tag = tag.strip_prefix("xx:").unwrap_or(&tag);
    tag.chars()
        .map(|c| {
            if c.is_whitespace() || c == '_' {
                '-'
            } else {
                c
            }
        })
        .collect()
}

/// What a card reads of a product, from an export line or a delta's document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Product {
    pub code: String,
    pub name: String,
    pub brands: String,
    pub brands_tags: Vec<String>,
    pub brand_owner: String,
    pub owner: String,
    pub quantity: String,
    pub nutriscore: String,
    pub nova_group: String,
    pub categories_tags: Vec<String>,
    pub labels_tags: Vec<String>,
    pub countries_tags: Vec<String>,
    pub emb_codes_tags: Vec<String>,
    pub scans: u64,
    pub image: String,
    /// `food`, or empty in the export (it holds food alone); another type is no card here.
    pub product_type: String,
    pub created: i64,
    pub modified: i64,
}
fn field(text: &str) -> String {
    let mut text = text.trim().to_owned();
    crate::model::truncate(&mut text, FIELD_MAX);
    text
}
/// An export field as written: one in quotes has them taken off and its doubled quotes made
/// single.
fn unquoted(text: &str) -> String {
    match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => text.to_owned(),
    }
}
/// Tags of a comma-separated export field.
fn tags(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty() && t.len() <= 256)
        .map(str::to_owned)
        .collect()
}
impl Product {
    /// A product of an export line, its fields by the header's columns.
    pub fn of_line(columns: &HashMap<String, usize>, fields: &[&[u8]]) -> Self {
        let get = |name: &str| -> String {
            columns
                .get(name)
                .and_then(|i| fields.get(*i))
                .map(|b| field(&unquoted(&String::from_utf8_lossy(b))))
                .unwrap_or_default()
        };
        Product {
            code: get("code"),
            name: get("product_name"),
            brands: get("brands"),
            brands_tags: tags(&get("brands_tags")),
            brand_owner: get("brand_owner"),
            owner: get("owner"),
            quantity: get("quantity"),
            nutriscore: get("nutriscore_grade"),
            nova_group: get("nova_group"),
            categories_tags: tags(&get("categories_tags")),
            labels_tags: tags(&get("labels_tags")),
            countries_tags: tags(&get("countries_tags")),
            emb_codes_tags: tags(&get("emb_codes_tags")),
            scans: get("unique_scans_n").parse().unwrap_or(0),
            image: get("image_small_url"),
            product_type: String::new(),
            created: get("created_t").parse().unwrap_or(0),
            modified: get("last_modified_t").parse().unwrap_or(0),
        }
    }
    /// A product of a delta's JSON document. Its front image is the one selected for its
    /// language (else the first selected), at 200 pixels, as the export names it.
    pub fn of_json(doc: &Value) -> Self {
        let text = |k: &str| -> String {
            match &doc[k] {
                Value::String(s) => field(s),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            }
        };
        let list = |k: &str| -> Vec<String> {
            match &doc[k] {
                Value::Array(a) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty() && t.len() <= 256)
                    .map(str::to_owned)
                    .collect(),
                Value::String(s) => tags(s),
                _ => vec![],
            }
        };
        let code = text("code");
        let lc = text("lc");
        // The English export names a product by its English name where it has one.
        let mut name = text("product_name_en");
        if name.is_empty() {
            name = text("product_name");
        }
        if name.is_empty() && !lc.is_empty() {
            name = text(&format!("product_name_{lc}"));
        }
        let front = &doc["images"]["selected"]["front"];
        let image = front
            .as_object()
            .and_then(|langs| {
                let lang = if langs.contains_key("en") {
                    Some("en")
                } else if langs.contains_key(&lc) {
                    Some(lc.as_str())
                } else {
                    langs.keys().next().map(String::as_str)
                }?;
                let rev = match &langs[lang]["rev"] {
                    Value::Number(n) => n.as_u64()?,
                    Value::String(s) => s.parse().ok()?,
                    _ => return None,
                };
                let ok = |s: &str| {
                    !s.is_empty()
                        && s.len() <= 8
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                };
                ok(lang).then(|| image_url(&code, lang, rev)).flatten()
            })
            .unwrap_or_default();
        Product {
            name,
            brands: text("brands"),
            brands_tags: list("brands_tags"),
            brand_owner: text("brand_owner"),
            owner: text("owner"),
            quantity: text("quantity"),
            nutriscore: text("nutriscore_grade"),
            nova_group: text("nova_group"),
            categories_tags: list("categories_tags"),
            labels_tags: list("labels_tags"),
            countries_tags: list("countries_tags"),
            emb_codes_tags: list("emb_codes_tags"),
            scans: doc["unique_scans_n"].as_u64().unwrap_or(0),
            image,
            product_type: text("product_type"),
            created: doc["created_t"].as_i64().unwrap_or(0),
            modified: doc["last_modified_t"].as_i64().unwrap_or(0),
            code,
        }
    }
}
/// The URL of a product's front image at 200 pixels: its barcode cut into folders as the
/// database stores it (padded to 13 digits, then `000/010/120/9159`).
pub fn image_url(code: &str, lang: &str, rev: u64) -> Option<String> {
    if !valid_code(code) {
        return None;
    }
    let code = format!("{code:0>13}");
    let folder = format!(
        "{}/{}/{}/{}",
        &code[..3],
        &code[3..6],
        &code[6..9],
        &code[9..]
    );
    Some(format!(
        "https://images.openfoodfacts.org/images/products/{folder}/front_{lang}.{rev}.200.jpg"
    ))
}
/// A barcode the database keys a product by: digits, at most 24.
fn valid_code(code: &str) -> bool {
    (1..=24).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_digit())
}

/// The forms of a barcode: as the database spells it, its GTIN-13 and GTIN-14, its UPC-A (a
/// GTIN-13 that starts with 0) and its EAN-8 (a code of 8 digits).
pub fn barcode_forms(code: &str) -> Vec<(&'static str, String)> {
    let mut forms = vec![("barcode", code.to_owned())];
    if let Some(gtin) = crate::barcode::gtin13(code) {
        forms.push(("gtin14", format!("0{gtin}")));
        if let Some(upc) = gtin.strip_prefix('0').filter(|_| code.len() != 8) {
            forms.push(("upc_a", upc.to_owned()));
        }
        forms.push(("gtin13", gtin));
        if code.len() == 8 {
            forms.push(("ean8", code.to_owned()));
        }
    }
    forms
}

/// The card of a product; `None` for one that is no card: no number for a barcode, another type
/// of product, no usable name and no brand.
pub fn card(product: &Product, tax: &Taxonomies) -> Option<Card> {
    let code = product.code.as_str();
    if !valid_code(code) {
        return None;
    }
    if !product.product_type.is_empty() && product.product_type != "food" {
        return None;
    }
    let name = Some(product.name.clone())
        .filter(|n| super::usable_name(n))
        .or_else(|| Some(product.brands.clone()).filter(|n| super::usable_name(n)))?;
    let gtin = crate::barcode::gtin13(code);
    let nutriscore = Some(product.nutriscore.to_ascii_lowercase())
        .filter(|g| matches!(g.as_str(), "a" | "b" | "c" | "d" | "e"))
        .unwrap_or_default();
    // The facts the `open_food_facts` source shows, under its names.
    let mut facts = Map::new();
    for (k, v) in [
        ("gtin", gtin.clone().unwrap_or_default()),
        ("brand", product.brands.clone()),
        ("quantity", product.quantity.clone()),
        ("nutriscore", nutriscore.clone()),
    ] {
        if !v.is_empty() && v.len() <= 256 {
            facts.insert(k.into(), Value::String(v));
        }
    }
    let mut shown = Map::new();
    shown.insert("site".into(), json!(SITE));
    shown.insert("facts".into(), Value::Object(facts));
    let image = Some(product.image.clone()).filter(|u| {
        u.starts_with("https://images.openfoodfacts.org/") && crate::sources::web_url(u).is_some()
    });
    if let Some(image) = &image {
        shown.insert("image".into(), json!(image));
    }
    let mut details = Map::new();
    details.insert("card".into(), Value::Object(shown));
    let mut put = |k: &str, v: &str| {
        if !v.is_empty() {
            details.insert(k.into(), json!(v));
        }
    };
    put("brands", &product.brands);
    put("brand_owner", &product.brand_owner);
    put("quantity", &product.quantity);
    put("nutriscore", &nutriscore);
    put(
        "nova_group",
        if matches!(product.nova_group.as_str(), "1" | "2" | "3" | "4") {
            &product.nova_group
        } else {
            ""
        },
    );
    for (k, list) in [
        ("countries", &product.countries_tags),
        ("categories", &product.categories_tags),
        ("labels", &product.labels_tags),
    ] {
        if !list.is_empty() {
            let kept: Vec<&String> = list.iter().take(VALUES_CAP).collect();
            details.insert(k.into(), json!(kept));
        }
    }
    if product.scans > 0 {
        details.insert("scans".into(), json!(product.scans));
    }
    if product.modified > 0 {
        details.insert("modified".into(), json!(product.modified));
    }
    // Identifiers of the product elsewhere: its barcode's forms, the Wikidata items of its
    // brands, categories and labels, its categories' food codes, its packagers' approval codes,
    // and the producer's account on the database.
    let mut ids: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut id = |scheme: &'static str, v: String| {
        if !v.is_empty() && v.len() <= 256 {
            let values = ids.entry(scheme).or_default();
            if values.len() < VALUES_CAP && !values.contains(&v) {
                values.push(v);
            }
        }
    };
    for (scheme, v) in barcode_forms(code) {
        id(scheme, v);
    }
    for tag in &product.brands_tags {
        if let Some(q) = tax.brands.get(&brand_tag(tag)) {
            id("brand_wikidata", q.clone());
        }
    }
    for tag in &product.categories_tags {
        if let Some((q, ciqual, agribalyse)) = tax.categories.get(&tag.to_ascii_lowercase()) {
            if let Some(q) = q {
                id("category_wikidata", q.clone());
            }
            if let Some(c) = ciqual {
                id("ciqual_food_code", c.clone());
            }
            if let Some(c) = agribalyse {
                id("agribalyse_food_code", c.clone());
            }
        }
    }
    for tag in &product.labels_tags {
        if let Some(q) = tax.labels.get(&tag.to_ascii_lowercase()) {
            id("label_wikidata", q.clone());
        }
    }
    for tag in &product.emb_codes_tags {
        id("packager_code", tag.clone());
    }
    if product.owner.starts_with("org-") {
        id("off_owner", product.owner.clone());
    }
    // Kept as data in the card's `ids` (bounded by `Card::checked`), not in its details.
    let ids: super::Ids = ids.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    fit(&mut details);
    // Scanned products rank above the rest; one with a picture a little higher.
    let mut fame = 0.05;
    if image.is_some() {
        fame += 0.05;
    }
    fame += ((1.0 + product.scans as f64).log10() * 0.15).min(0.6);
    let description = [
        Some(product.brands.clone()).filter(|b| !b.is_empty() && *b != name),
        Some(product.quantity.clone()).filter(|q| !q.is_empty()),
        Some(format!("barcode {code}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    Some(Card {
        source: String::new(),
        source_id: code.to_owned(),
        uri: page(code),
        r#type: crate::kinds::products::TYPE.into(),
        name,
        other_names: vec![],
        description: Some(description),
        labels: vec![],
        keys: gtin.map(|g| vec![format!("gtin:{g}")]).unwrap_or_default(),
        related_uris: vec![],
        point: None,
        fame: fame as f32,
        details,
        ids,
    })
}
/// `details` within the table's cap: the tag lists cut from their end until it fits, then the
/// longest texts dropped.
fn fit(details: &mut Map<String, Value>) {
    let len = |d: &Map<String, Value>| super::jsonb_text_len(&Value::Object(d.clone()));
    let cap = super::DETAILS_CAP - 64;
    if len(details) <= cap {
        return;
    }
    for k in ["categories", "labels", "countries"] {
        while len(details) > cap {
            let Some(values) = details.get_mut(k).and_then(Value::as_array_mut) else {
                break;
            };
            if values.pop().is_none() {
                break;
            }
        }
    }
    for k in ["brands", "brand_owner", "quantity"] {
        if len(details) > cap {
            details.remove(k);
        }
    }
}

/// The mark a delta's reader puts on a product that is no card now (its card goes); taken off
/// before anything is written.
const REMOVE: &str = "remove";

/// A full import's reading: the export's lines as cards, in parts.
fn read_export(
    input: &Input,
    client: &fetch::Client,
    handle: &tokio::runtime::Handle,
    tax: &Taxonomies,
    sink: &mut dyn FnMut(Vec<Card>) -> bool,
) -> Result<()> {
    let at = input.at();
    // A local file may be the export unpacked: the text's own cap; a download is the gzip file.
    let max = match input {
        Input::File(_) => TEXT_MAX,
        Input::Url(_) => EXPORT_MAX,
    };
    let mut reader = text_of(input.open(client, handle, max)?, TEXT_MAX, &at, false)?;
    let mut line = Vec::new();
    match next_line(&mut reader, &mut line).map_err(|e| io_failure(e, &at))? {
        Some(true) => {}
        _ => anyhow::bail!(Failure::new("schema").at(at)),
    }
    let columns: HashMap<String, usize> = line
        .split(|&b| b == b'\t')
        .enumerate()
        .map(|(i, name)| {
            (
                String::from_utf8_lossy(name)
                    .trim_start_matches('\u{feff}')
                    .trim()
                    .to_owned(),
                i,
            )
        })
        .collect();
    if !REQUIRED.iter().all(|c| columns.contains_key(*c)) {
        anyhow::bail!(Failure::new("schema").at(at));
    }
    let mut part = Vec::with_capacity(fetch::PART);
    let mut read = 0u64;
    while let Some(whole) = next_line(&mut reader, &mut line).map_err(|e| io_failure(e, &at))? {
        read += 1;
        if read > RECORDS_CAP {
            anyhow::bail!(Failure::new("size").at(at));
        }
        if bulk_stopped() {
            anyhow::bail!(Failure::new("stopped").at(at));
        }
        if !whole || line.is_empty() {
            continue;
        }
        let fields: Vec<&[u8]> = line.split(|&b| b == b'\t').collect();
        if let Some(card) = card(&Product::of_line(&columns, &fields), tax) {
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
/// An update's reading of one delta file: each product document as a card, or marked to go
/// when it is no card now. A line that is no JSON document is skipped.
fn read_delta(
    input: &Input,
    client: &fetch::Client,
    handle: &tokio::runtime::Handle,
    tax: &Taxonomies,
    sink: &mut dyn FnMut(Vec<Card>) -> bool,
) -> Result<()> {
    let at = input.at();
    let max = match input {
        Input::File(_) => DELTA_TEXT_MAX,
        Input::Url(_) => DELTA_MAX,
    };
    let gz = match input {
        Input::Url(url) => url.path().ends_with(".gz"),
        Input::File(path) => path.extension().is_some_and(|e| e == "gz"),
    };
    let mut reader = text_of(input.open(client, handle, max)?, DELTA_TEXT_MAX, &at, gz)?;
    let mut documents = 0u64;
    let mut line = Vec::new();
    let mut part = Vec::with_capacity(fetch::PART);
    let mut read = 0u64;
    while let Some(whole) = next_line(&mut reader, &mut line).map_err(|e| io_failure(e, &at))? {
        read += 1;
        if read > RECORDS_CAP {
            anyhow::bail!(Failure::new("size").at(at));
        }
        if bulk_stopped() {
            anyhow::bail!(Failure::new("stopped").at(at));
        }
        if !whole || line.is_empty() {
            continue;
        }
        let Ok(doc) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        documents += 1;
        let product = Product::of_json(&doc);
        if !valid_code(&product.code) {
            continue;
        }
        let deleted = doc["deleted"].as_str() == Some("on") || doc["deleted"] == json!(true);
        match card(&product, tax).filter(|_| !deleted) {
            Some(card) => part.push(card),
            None => {
                let mut details = Map::new();
                details.insert(REMOVE.into(), json!(true));
                part.push(Card {
                    source_id: product.code,
                    details,
                    ..Card::default()
                });
            }
        }
        if part.len() >= fetch::PART && !sink(std::mem::take(&mut part)) {
            return Ok(());
        }
    }
    if read > 0 && documents == 0 {
        anyhow::bail!(Failure::new("schema").at(at));
    }
    if !part.is_empty() {
        sink(part);
    }
    Ok(())
}

#[async_trait]
impl Importer for OpenFoodFacts {
    fn catalogue(&self) -> Catalogue {
        Catalogue::Openfoodfacts
    }
    fn source(&self) -> Option<String> {
        match &self.source {
            Source::Official => None,
            Source::Dir(dir) => Some(dir.display().to_string()),
        }
    }
    /// Nothing is written to disk: the files stream (a taxonomy is held in memory).
    fn disk_need(&self, _run: Run, _state: &State) -> u64 {
        0
    }
    fn update_every(&self) -> Duration {
        UPDATE_EVERY
    }
    async fn import(&self, job: &mut Job<'_>) -> Result<()> {
        self.import_run(job).await
    }
    /// The delta files newer than what the cards hold, oldest first; a full import instead when
    /// one was asked for, a month after the last full import, and, once the export is newer than
    /// the one the cards hold, when the deltas listed no longer reach back to what the cards hold
    /// or when one of them was refused.
    async fn update(&self, job: &mut Job<'_>) -> Result<UpdateEnd> {
        if job.state().import_requested.is_some() {
            return Ok(UpdateEnd::NeedsImport(super::run::REQUESTED));
        }
        let last_full = job.state().last_import_at;
        if self.source == Source::Official
            && last_full.is_none_or(|at| (chrono::Utc::now() - at).num_seconds() > FULL_EVERY)
        {
            return Ok(UpdateEnd::NeedsImport(
                "a month since the last full import (deltas hold no deleted product)",
            ));
        }
        let to = job.position().and_then(|p| p["to"].as_i64());
        // The official export's time: what a full import holds whatever the deltas before it say
        // (a directory's export says nothing of its deltas).
        let export_at = job
            .position()
            .and_then(|p| p["at"].as_str())
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.timestamp())
            .filter(|_| self.source == Source::Official);
        let (mut files, covered) = self.delta_files(to, export_at).await?;
        // A file of the margin before the export refused before is skipped, not imported over.
        files.retain(|f| {
            !(export_at.is_some_and(|at| f.until <= at) && job.refused_before(&json!(f.name)))
        });
        let stuck = if !covered {
            Some("the delta files listed leave a gap after what the cards hold")
        } else if files.iter().any(|f| job.refused_before(&json!(f.name))) {
            Some("a delta file was refused")
        } else {
            None
        };
        if let Some(why) = stuck {
            if self.source == Source::Official {
                // The same export again would leave the cards as they are, before the same file.
                let (newest, _) = self.export_input()?.version(&self.client).await?;
                if job.position().is_some_and(|p| p["version"] == newest) {
                    tracing::info!(
                        catalogue = "openfoodfacts",
                        why,
                        "the cards wait for a newer export"
                    );
                    return Ok(UpdateEnd::Done);
                }
            }
            return Ok(UpdateEnd::NeedsImport(why));
        }
        if !files.is_empty() {
            self.update_run(job, files).await?;
        }
        Ok(UpdateEnd::Done)
    }
}

/// The importer `pinakesd` runs; none without the operator's contact (`http.contact`).
pub fn importer(config: &Config) -> Option<Arc<dyn Importer>> {
    if config.egress.contact.is_empty() {
        if config.catalogues.enabled(Catalogue::Openfoodfacts) {
            tracing::warn!(
                catalogue = "openfoodfacts",
                "the Open Food Facts importer starts only with http.contact set (its files are asked for with the operator's contact)"
            );
        }
        return None;
    }
    match OpenFoodFacts::new(Source::Official, &config.egress.contact) {
        Ok(importer) => Some(Arc::new(importer)),
        Err(error) => {
            tracing::warn!(catalogue = "openfoodfacts", error = %crate::resolver::error_class(&error), "the Open Food Facts importer did not start");
            None
        }
    }
}
/// How often an update runs: the database publishes one delta file a day.
pub const UPDATE_EVERY: Duration = Duration::from_secs(12 * 3600);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delta_file_name_gives_its_span() {
        assert_eq!(
            delta_span("openfoodfacts_products_1795242815_1795329625.json.gz"),
            Some((1795242815, 1795329625))
        );
        for bad in [
            "openfoodfacts_products_1795329625_1795242815.json.gz",
            "openfoodfacts_products_x_1.json.gz",
            "../openfoodfacts_products_1_2.json.gz",
            "openfoodfacts_products_1_2.csv",
        ] {
            assert_eq!(delta_span(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_quoted_export_field_is_read_unquoted() {
        assert_eq!(
            unquoted("\"Vegetarian \"\"Bo Kho\"\" Seasoning\""),
            "Vegetarian \"Bo Kho\" Seasoning"
        );
        assert_eq!(unquoted("plain"), "plain");
    }

    #[test]
    fn a_barcode_has_its_forms() {
        let forms: BTreeMap<_, _> = barcode_forms("0041196910759").into_iter().collect();
        assert_eq!(forms["gtin13"], "0041196910759");
        assert_eq!(forms["gtin14"], "00041196910759");
        assert_eq!(forms["upc_a"], "041196910759");
        assert!(!forms.contains_key("ean8"));
        // An EAN-8 is no UPC-A.
        let ean8: BTreeMap<_, _> = barcode_forms("40170725").into_iter().collect();
        assert!(!ean8.contains_key("upc_a"));
        let forms: BTreeMap<_, _> = barcode_forms("40170725").into_iter().collect();
        assert_eq!(forms["ean8"], "40170725");
        assert_eq!(forms["barcode"], "40170725");
        // A code whose check digit is wrong keeps only its spelling.
        assert_eq!(barcode_forms("3017620422004").len(), 1);
    }

    #[test]
    fn an_image_url_cuts_the_barcode_into_folders() {
        assert_eq!(
            image_url("0000101209159", "fr", 4).as_deref(),
            Some("https://images.openfoodfacts.org/images/products/000/010/120/9159/front_fr.4.200.jpg")
        );
        assert_eq!(
            image_url("40170725", "de", 2).as_deref(),
            Some("https://images.openfoodfacts.org/images/products/000/004/017/0725/front_de.2.200.jpg")
        );
        assert_eq!(image_url("12a", "de", 2), None);
    }

    #[test]
    fn a_line_longer_than_the_cap_is_skipped_whole() {
        let mut text = vec![b'a'; LINE_MAX + 10];
        text.extend(b"\nnext\r\n");
        let mut reader: &[u8] = &text;
        let mut line = vec![];
        assert_eq!(next_line(&mut reader, &mut line).unwrap(), Some(false));
        assert_eq!(next_line(&mut reader, &mut line).unwrap(), Some(true));
        assert_eq!(line, b"next");
        assert_eq!(next_line(&mut reader, &mut line).unwrap(), None);
    }

    #[test]
    fn a_product_and_its_document_make_the_same_card() {
        let mut tax = Taxonomies::default();
        tax.add(
            "brands",
            &json!({"xx:ferrero": {"wikidata": {"en": "Q207044"}}}),
        );
        tax.add(
            "categories",
            &json!({"en:hazelnut-spreads": {"wikidata": {"en": "Q1100001"}, "ciqual_food_code": {"en": "31032"}}}),
        );
        let doc = json!({
            "code": "3017620422003", "lc": "fr", "product_name": "Nutella", "brands": "Ferrero",
            "brands_tags": ["ferrero"], "quantity": "400 g", "nutriscore_grade": "e",
            "categories_tags": ["en:spreads", "en:hazelnut-spreads"], "unique_scans_n": 9000,
            "emb_codes_tags": ["fr-62-123-ec"], "product_type": "food",
            "images": {"selected": {"front": {"fr": {"rev": 7}}}}
        });
        let card = card(&Product::of_json(&doc), &tax).unwrap();
        assert_eq!(
            card.uri,
            "https://world.openfoodfacts.org/product/3017620422003"
        );
        assert_eq!(card.keys, ["gtin:3017620422003"]);
        assert_eq!(card.details["card"]["facts"]["nutriscore"], "e");
        assert!(card.details.get("ids").is_none());
        assert_eq!(card.ids["brand_wikidata"], ["Q207044"]);
        assert_eq!(card.ids["ciqual_food_code"], ["31032"]);
        assert_eq!(card.ids["packager_code"], ["fr-62-123-ec"]);
        assert!(card.details["card"]["image"]
            .as_str()
            .unwrap()
            .ends_with("/301/762/042/2003/front_fr.7.200.jpg"));
        // Another type of product, and a product with no name nor brand, are no card.
        let mut beauty = doc.clone();
        beauty["product_type"] = json!("beauty");
        assert!(super::card(&Product::of_json(&beauty), &tax).is_none());
        let nameless = json!({"code": "3017620422003"});
        assert!(super::card(&Product::of_json(&nameless), &tax).is_none());
    }
}
