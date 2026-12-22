//! The background fill of catalogue cards' images and links: it asks the questions opening a card
//! would ask ([`super::Reader`]), before anyone opens it, so that searches and lists show images.
//!
//! First the cards a search or a lookup just showed without an image ([`Shown`]), the newest
//! first; then the best known cards of each type in each catalogue that is on ([`Walk`]),
//! `limits.catalogue_image_fill` of each type, the first of every type before the next of any. A
//! finished walk starts over after a full import and every [`WALK_EVERY`]: it asks what has come
//! due since (an answer's time is up, a failed read's wait is over). What was answered is stored,
//! so after a restart the walk goes through the same cards and asks only the rest.
//!
//! Each service is asked one request at a time, at the egress's pace for its host, about many
//! identifiers at once where it takes them ([`Service::most`]). A request waits while an opened
//! card's reads are under way. A service that is busy, or fails several times in a row, is left
//! alone for a while, longer each time; its cards wait for a later walk.
//!
//! While Wikidata's full import runs, Wikidata is not asked: the import asks the same host for its
//! labels, one request at a time with everything else here, and would wait behind the fill. The
//! other services are asked as ever; the cards with an open question to Wikidata are come back to
//! once the import has ended, however it did.
use super::*;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use std::collections::VecDeque;
use tokio::{sync::Notify, time::Instant};

/// The pass's name among the background loops (`telemetry::BACKGROUND_LOOPS`).
const PASS: &str = "catalogue_images";
/// How long after its start a finished walk of a catalogue starts over, and how long after it
/// left cards of a service that did not answer.
const WALK_EVERY: Duration = Duration::from_secs(6 * 3600);
const WALK_AGAIN: Duration = Duration::from_secs(600);
/// How often a lane with nothing to do looks for a new walk, and its wait after a failed pass.
const CHECK_EVERY: Duration = Duration::from_secs(60);
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// The most shown cards that wait in a lane: past it the oldest is forgotten, until a search
/// shows it again.
const SHOWN: usize = 1000;
/// The most pages of a walk read for one batch: most cards of a later walk have nothing due.
const PAGES: usize = 20;
/// The rounds of questions about one batch: a card's next source is asked when the one before it
/// has no image.
const ROUNDS: usize = ASKS + 2;
/// The longest a request about several identifiers takes once it has its turn: an opened card's
/// waits behind it.
const REQUEST: Duration = Duration::from_secs(5);
/// The longest a request waits for opened cards' reads to end, and for its service's next turn;
/// a service left alone for longer is passed over.
const PATIENCE: Duration = Duration::from_secs(10);

/// The cards that are filled apart from the others: a film's poster (TMDB) and a cover (the Cover
/// Art Archive) take one request each, and neither holds up the cards whose services answer about
/// many identifiers at once.
const FILMS: usize = 0;
const MUSIC: usize = 1;
const REST: usize = 2;
const LANES: usize = 3;
fn lane(type_name: &str) -> usize {
    let path = model::type_path(type_name);
    let is = |types: [&str; 2]| path.iter().any(|t| types.contains(&t.as_str()));
    if is(["Movie", "TVSeries"]) {
        FILMS
    } else if is(["MusicAlbum", "MusicRecording"]) {
        MUSIC
    } else {
        REST
    }
}
/// The cards a lane fills at once.
fn batch(lane: usize) -> usize {
    match lane {
        REST => 50,
        _ => 10,
    }
}

/// The cards searches and lookups showed without an image, by lane, each once. Kept in memory
/// only: a search that shows them again after a restart queues them again.
#[derive(Default)]
pub struct Shown {
    waiting: [Mutex<VecDeque<Waiting>>; LANES],
    wake: [Notify; LANES],
}
struct Waiting {
    id: String,
    plan: Plan,
    /// Whether it has a question to Wikidata and waits for the end of its import.
    left: bool,
}
impl Shown {
    /// Queue the card `id` with its plan.
    pub(super) fn push(&self, id: &str, plan: Plan) {
        let Some(ask) = plan.asks.first() else {
            return;
        };
        let lane = lane(&ask.type_name);
        {
            let mut waiting = self.lane(lane);
            if waiting.iter().any(|other| other.id == id) {
                return;
            }
            if waiting.len() >= SHOWN {
                waiting.pop_front();
            }
            waiting.push_back(Waiting {
                id: id.to_owned(),
                plan,
                left: false,
            });
        }
        self.count();
        self.wake[lane].notify_one();
    }
    /// Up to `most` cards of `lane`, the newest first; while Wikidata's import runs (`importing`)
    /// none of those that wait for its end.
    fn take(&self, lane: usize, most: usize, importing: bool) -> Vec<(String, Plan)> {
        let mut taken = vec![];
        {
            let mut waiting = self.lane(lane);
            let mut at = waiting.len();
            while at > 0 && taken.len() < most {
                at -= 1;
                if !(importing && waiting[at].left) {
                    taken.extend(waiting.remove(at).map(|card| (card.id, card.plan)));
                }
            }
        }
        if !taken.is_empty() {
            self.count();
        }
        taken
    }
    /// Put the card `id` back, behind the others that wait for the end of Wikidata's import and
    /// before all the rest: past the most that wait, the oldest is forgotten first.
    fn leave(&self, lane: usize, id: String, plan: Plan) {
        {
            let mut waiting = self.lane(lane);
            if waiting.len() >= SHOWN || waiting.iter().any(|other| other.id == id) {
                return;
            }
            let left = waiting.iter().take_while(|other| other.left).count();
            let card = Waiting {
                id,
                plan,
                left: true,
            };
            waiting.insert(left, card);
        }
        self.count();
    }
    fn lane(&self, lane: usize) -> std::sync::MutexGuard<'_, VecDeque<Waiting>> {
        self.waiting[lane].lock().unwrap_or_else(|e| e.into_inner())
    }
    fn count(&self) {
        let waiting = (0..LANES).map(|lane| self.lane(lane).len()).sum();
        crate::telemetry::catalogue_images_shown(waiting);
    }
}

/// Who answers a question.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Service {
    Commons,
    Wikidata,
    /// Open Library by ISBN, and by its own IDs: two requests.
    Isbn,
    OpenLibrary,
    Apple,
    CoverArt,
    Films,
}
const SERVICES: [Service; 7] = [
    Service::Commons,
    Service::Wikidata,
    Service::Isbn,
    Service::OpenLibrary,
    Service::Apple,
    Service::CoverArt,
    Service::Films,
];
impl Service {
    fn of(key: &str) -> Option<Self> {
        Some(match key.split(':').next()? {
            "commons" => Self::Commons,
            "wikidata" => Self::Wikidata,
            "isbn" => Self::Isbn,
            "openlibrary" => Self::OpenLibrary,
            "podcast" => Self::Apple,
            "mb" => Self::CoverArt,
            "imdb" => Self::Films,
            _ => return None,
        })
    }
    /// The most identifiers one request asks about.
    fn most(self) -> usize {
        match self {
            Self::Commons => wikimedia::FILES,
            Self::Wikidata | Self::Isbn | Self::OpenLibrary | Self::Apple => 50,
            Self::CoverArt | Self::Films => 1,
        }
    }
}
fn wikidata(ask: &Ask) -> bool {
    Service::of(&ask.key) == Some(Service::Wikidata)
}
/// A service as the fill asks it: one request at a time (`turn`).
struct Host {
    turn: tokio::sync::Mutex<()>,
    state: Mutex<Answering>,
}
/// How a service has answered: when it is asked next, and about how many identifiers at once.
#[derive(Clone, Copy)]
struct Answering {
    next: Instant,
    /// Its failed requests in a row.
    failures: u32,
    size: usize,
    /// The requests answered since `size` last changed.
    answered: u32,
}
impl Host {
    fn state(&self) -> std::sync::MutexGuard<'_, Answering> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Whether it is left alone for longer than a request waits.
    fn away(&self) -> bool {
        self.state().next > Instant::now() + PATIENCE
    }
    /// A request was answered. After a few, one asks about twice as many identifiers again.
    fn answered(&self, most: usize) {
        let mut state = self.state();
        state.failures = 0;
        state.answered += 1;
        if state.answered >= 8 && state.size < most {
            state.size = (state.size * 2).min(most);
            state.answered = 0;
        }
    }
    /// A request about `asked` identifiers was too much, or one of them spoils it: the next ones
    /// ask about half as many.
    fn halve(&self, asked: usize) {
        let mut state = self.state();
        state.size = (asked / 2).max(1);
        state.answered = 0;
    }
    /// A request failed. A service that names a wait is left alone that long, and one that failed
    /// three times in a row a minute, each doubling with every failure, to an hour.
    fn failed(&self, error: &anyhow::Error) {
        let named = error
            .downcast_ref::<crate::resolver::RetryLater>()
            .map(|r| r.seconds);
        let mut state = self.state();
        let wait = match (paced(error), named) {
            // Its next turn here is further away: no failure of it.
            (Some(seconds), _) => seconds,
            (None, named) => {
                state.failures = state.failures.saturating_add(1);
                let doubled = |from: u64, past: u32| {
                    from.saturating_mul(1 << state.failures.saturating_sub(past).min(12))
                };
                match named {
                    Some(seconds) => doubled(seconds, 1),
                    None if state.failures >= 3 => doubled(60, 3),
                    None => return,
                }
            }
        };
        state.next = Instant::now() + Duration::from_secs(wait.min(3600));
    }
}

/// A card to fill.
struct Unfilled {
    plan: Plan,
    /// Whether neither its stored link nor its own card has an image.
    imageless: bool,
    /// The catalogue whose walk came to it; none for a card a search showed.
    walked: Option<&'static str>,
    /// The ID of a card a search showed.
    shown: Option<String>,
}
impl Unfilled {
    /// What to ask about it now: the best source that may still have an image, and its Wikidata
    /// item, whose links a card nobody shared shows. While Wikidata's import runs (`importing`),
    /// as if there were no questions to Wikidata.
    fn next(&self, rows: &HashMap<String, Stored>, config: &Config, importing: bool) -> Vec<Ask> {
        let (mut asks, _) = due(&self.plan, rows, config, self.imageless);
        asks.retain(|ask| !(importing && wikidata(ask)));
        let mut first = true;
        asks.retain(|ask| std::mem::take(&mut first) || links_wanted(ask, self.plan.shared));
        asks
    }
    /// Whether it has a question to Wikidata that no answer has settled.
    fn asks_wikidata(&self, rows: &HashMap<String, Stored>, config: &Config) -> bool {
        self.next(rows, config, false).iter().any(wikidata)
    }
    fn has_image(&self, rows: &HashMap<String, Stored>, config: &Config) -> bool {
        let mut answers = self.plan.asks.iter().filter_map(|a| rows.get(&a.key));
        !self.imageless || answers.any(|r| self.plan.takes(r) && r.image(config).is_some())
    }
}

/// Where a lane is in its walk.
#[derive(Default)]
struct Walk {
    /// The types still to read, the next first.
    ahead: VecDeque<Cursor>,
    /// When each catalogue is walked again at the latest, and the full import its last walk
    /// began after.
    again: HashMap<&'static str, (Instant, DateTime<Utc>)>,
    /// The catalogues walked again as soon as Wikidata's import has ended: cards of theirs have an
    /// open question to it.
    left: HashSet<&'static str>,
}
impl Walk {
    /// Walk the catalogues that `left` names again soon: cards of theirs were passed over.
    fn again_soon(&mut self, left: impl Fn(&str) -> bool) {
        let soon = Instant::now() + WALK_AGAIN;
        for (catalogue, (again, _)) in &mut self.again {
            if left(catalogue) {
                *again = soon.min(*again);
            }
        }
    }
}
/// The cards of one type in one catalogue, from the best known down.
struct Cursor {
    catalogue: &'static str,
    type_name: String,
    /// The fame and ID of the last card read.
    after: (f32, i64),
    left: usize,
}

struct Fill {
    pool: PgPool,
    reader: Reader,
    hosts: [Host; SERVICES.len()],
    /// By catalogue and lane: the cards its last walk has read, and those of them with an image.
    walked: Mutex<BTreeMap<(&'static str, usize), [i64; 2]>>,
    /// The lanes whose last pass failed.
    failing: Mutex<[bool; LANES]>,
}

/// Fills cards until shutdown. With every catalogue off, reads and asks nothing.
pub async fn run(pool: PgPool, reader: Reader, mut shutdown: watch::Receiver<bool>) {
    if reader.cx.config.catalogues.enabled_names().is_empty() {
        let _ = shutdown.changed().await;
        return;
    }
    let fill = Fill::new(pool, reader);
    tokio::select! {
        _ = shutdown.changed() => {}
        _ = async { tokio::join!(fill.run(FILMS), fill.run(MUSIC), fill.run(REST)) } => {}
    }
}
/// Tests and measurements: fills until no shown card waits and every catalogue is walked once.
#[doc(hidden)]
#[cfg(any(test, feature = "test-util"))]
pub async fn once(pool: PgPool, reader: Reader) -> Result<()> {
    let mut walks = Default::default();
    Fill::new(pool, reader).whole(&mut walks).await
}
/// Tests: as [`once`]; then `between`; then the same fill goes on with its walks as they stand.
#[doc(hidden)]
#[cfg(any(test, feature = "test-util"))]
pub async fn twice(
    pool: PgPool,
    reader: Reader,
    between: impl std::future::Future<Output = ()>,
) -> Result<()> {
    let fill = Fill::new(pool, reader);
    let mut walks = Default::default();
    fill.whole(&mut walks).await?;
    between.await;
    fill.whole(&mut walks).await
}

impl Fill {
    fn new(pool: PgPool, reader: Reader) -> Self {
        let hosts = SERVICES.map(|service| Host {
            turn: tokio::sync::Mutex::default(),
            state: Mutex::new(Answering {
                next: Instant::now(),
                failures: 0,
                size: service.most(),
                answered: 0,
            }),
        });
        Self {
            pool,
            reader,
            hosts,
            walked: Mutex::default(),
            failing: Mutex::default(),
        }
    }
    fn config(&self) -> &Config {
        &self.reader.cx.config
    }
    /// Every lane's passes until none has more.
    #[cfg(any(test, feature = "test-util"))]
    async fn whole(&self, [films, music, rest]: &mut [Walk; LANES]) -> Result<()> {
        async fn lane(fill: &Fill, lane: usize, walk: &mut Walk) -> Result<()> {
            while fill.pass(lane, walk).await? {}
            Ok(())
        }
        tokio::try_join!(
            lane(self, FILMS, films),
            lane(self, MUSIC, music),
            lane(self, REST, rest)
        )?;
        Ok(())
    }
    async fn run(&self, lane: usize) {
        let mut walk = Walk::default();
        loop {
            let pass = self.pass(lane, &mut walk).await;
            // A pass of one lane says nothing about another that keeps failing.
            let failing = {
                let mut failing = self.failing.lock().unwrap_or_else(|e| e.into_inner());
                failing[lane] = pass.is_err();
                failing.contains(&true)
            };
            if pass.is_err() || !failing {
                crate::telemetry::background_pass(PASS, &pass);
            }
            match pass {
                Ok(true) => {}
                Ok(false) => {
                    let shown = self.reader.shown.wake[lane].notified();
                    let _ = tokio::time::timeout(CHECK_EVERY, shown).await;
                }
                Err(error) => {
                    tracing::warn!(
                        kind = crate::resolver::error_class(&error),
                        "filling catalogue cards' images failed; it goes on in half a minute"
                    );
                    // What this pass had begun is not read again before the next walk.
                    walk.again_soon(|_| true);
                    tokio::time::sleep(RETRY_AFTER).await;
                }
            }
        }
    }
    /// Fill the next cards of `lane`: those shown, and the walk's when they leave room. Whether
    /// there may be more.
    async fn pass(&self, lane: usize, walk: &mut Walk) -> Result<bool> {
        let importing = self.importing().await?;
        let shown = self.reader.shown.take(lane, batch(lane), importing);
        let mut cards: Vec<Unfilled> = shown
            .into_iter()
            .map(|(id, plan)| Unfilled {
                plan,
                imageless: true,
                walked: None,
                shown: Some(id),
            })
            .collect();
        self.start(lane, walk, importing).await?;
        for _ in 0..PAGES {
            if cards.len() >= batch(lane) {
                break;
            }
            let Some(cursor) = walk.ahead.pop_front() else {
                break;
            };
            let (page, next) = self.page(cursor, batch(lane)).await?;
            walk.ahead.extend(next);
            let rows = stored(&self.pool, page.iter().map(|c| &c.plan)).await?;
            let (open, done): (Vec<_>, Vec<_>) = page
                .into_iter()
                .partition(|card| !card.next(&rows, self.config(), false).is_empty());
            self.count(lane, &done, &rows);
            cards.extend(open);
        }
        if cards.is_empty() {
            return Ok(!walk.ahead.is_empty());
        }
        let (rows, whole) = self.fill(&cards, importing).await?;
        self.count(lane, &cards, &rows);
        if !whole {
            walk.again_soon(|catalogue| cards.iter().any(|c| c.walked == Some(catalogue)));
        }
        if importing {
            // The newest shown come first, and are put back last.
            for card in cards.into_iter().rev() {
                if card.asks_wikidata(&rows, self.config()) {
                    walk.left.extend(card.walked);
                    if let Some(id) = card.shown {
                        self.reader.shown.leave(lane, id, card.plan);
                    }
                }
            }
        }
        Ok(true)
    }
    /// Whether this daemon's full import of Wikidata runs now: not while it waits for its turn or
    /// for free disk, nor after a failure until it is tried again.
    async fn importing(&self) -> Result<bool> {
        let wikidata = Catalogue::Wikidata.name();
        if !self.config().catalogues.enabled_names().contains(&wikidata) {
            return Ok(false);
        }
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM catalogue_state WHERE catalogue=$1 AND run='import' AND phase='import' AND waiting IS NULL)",
        )
        .bind(wikidata)
        .fetch_one(&self.pool)
        .await?)
    }
    /// Begin the walks that are due: of the catalogues that have finished a full import, those not
    /// walked since it, those walked long enough ago, and those with cards left for the end of
    /// Wikidata's import, unless it still runs (`importing`).
    async fn start(&self, lane: usize, walk: &mut Walk, importing: bool) -> Result<()> {
        let most = self.config().api.catalogue_image_fill;
        let imported: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT catalogue,last_import_at FROM catalogue_state WHERE catalogue=ANY($1) AND last_import_at IS NOT NULL",
        )
        .bind(self.config().catalogues.enabled_names())
        .fetch_all(&self.pool)
        .await?;
        for (name, import) in imported {
            let Some(catalogue) = Catalogue::parse(&name).map(Catalogue::name) else {
                continue;
            };
            let under_way = walk.ahead.iter().any(|c| c.catalogue == catalogue);
            let due = match walk.again.get(catalogue) {
                Some((again, before)) => {
                    let left = !importing && walk.left.contains(catalogue);
                    *before != import || (!under_way && (left || *again <= Instant::now()))
                }
                None => true,
            };
            if most == 0 || !due {
                continue;
            }
            // Each type in one step of the index on (catalogue, type, fame).
            let types: Vec<String> = sqlx::query_scalar(
                "WITH RECURSIVE t AS ((SELECT type FROM catalogue_card WHERE catalogue=$1 ORDER BY type LIMIT 1) \
                 UNION ALL SELECT (SELECT c.type FROM catalogue_card c WHERE c.catalogue=$1 AND c.type>t.type ORDER BY c.type LIMIT 1) FROM t WHERE t.type IS NOT NULL) \
                 SELECT type FROM t WHERE type IS NOT NULL",
            )
            .bind(catalogue)
            .fetch_all(&self.pool)
            .await?;
            walk.ahead.retain(|c| c.catalogue != catalogue);
            let types = types.into_iter().filter(|t| self::lane(t) == lane);
            walk.ahead.extend(types.map(|type_name| Cursor {
                catalogue,
                type_name,
                // Above every fame.
                after: (2.0, 0),
                left: most,
            }));
            let again = Instant::now() + WALK_EVERY;
            walk.again.insert(catalogue, (again, import));
            walk.left.remove(catalogue);
            self.walked().insert((catalogue, lane), [0, 0]);
        }
        Ok(())
    }
    /// The next `size` cards of `cursor` with their plans, and where the type goes on.
    async fn page(&self, cursor: Cursor, size: usize) -> Result<(Vec<Unfilled>, Option<Cursor>)> {
        #[derive(sqlx::FromRow)]
        struct Row {
            fame: f32,
            shared: bool,
            pictured: bool,
            #[sqlx(flatten)]
            card: Held,
        }
        let size = size.min(cursor.left);
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT c.fame,r.id IS NOT NULL AS shared,coalesce(r.pictured,false) AS pictured,{HELD} \
             FROM (SELECT * FROM catalogue_card WHERE catalogue=$1 AND type=$2 AND fame<=$3 AND (fame<$3 OR id>$4) ORDER BY fame DESC,id LIMIT $5) c \
             LEFT JOIN LATERAL (SELECT r.id,r.doc->>'image' IS NOT NULL AS pictured FROM resource r WHERE (r.catalogue_card=c.id OR r.uri=c.uri) AND r.status='ok' ORDER BY r.id LIMIT 1) r ON true \
             ORDER BY c.fame DESC,c.id"
        ))
        .bind(cursor.catalogue)
        .bind(&cursor.type_name)
        .bind(cursor.after.0)
        .bind(cursor.after.1)
        .bind(size as i64)
        .fetch_all(&self.pool)
        .await?;
        let next = rows
            .last()
            .filter(|_| rows.len() == size)
            .map(|last| Cursor {
                after: (last.fame, last.card.id),
                left: cursor.left - size,
                type_name: cursor.type_name,
                catalogue: cursor.catalogue,
            });
        let pictured: Vec<bool> = rows.iter().map(|r| r.pictured).collect();
        let own = rows.into_iter().enumerate().map(|(n, row)| Wanted {
            n,
            shared: row.shared,
            card: row.card,
        });
        let on = self.config().catalogues.enabled_names();
        let plans = planned(&self.pool, &on, own.collect()).await?;
        let cards = plans.into_iter().map(|(n, plan)| Unfilled {
            imageless: !pictured[n] && plan.image.is_none(),
            plan,
            walked: Some(cursor.catalogue),
            shown: None,
        });
        Ok((cards.collect(), next.filter(|c| c.left > 0)))
    }

    /// Ask what is open about `cards`, round by round, Wikidata not while its import runs
    /// (`importing`). The answers stored for them then, and whether no other service was passed
    /// over.
    async fn fill(
        &self,
        cards: &[Unfilled],
        importing: bool,
    ) -> Result<(HashMap<String, Stored>, bool)> {
        let mut whole = true;
        let mut rows = stored(&self.pool, cards.iter().map(|c| &c.plan)).await?;
        for _ in 0..ROUNDS {
            let mut seen = HashSet::new();
            let mut asks: BTreeMap<Service, Vec<Ask>> = BTreeMap::new();
            let next = |c: &Unfilled| c.next(&rows, self.config(), importing);
            for ask in cards.iter().flat_map(next) {
                let Some(service) = Service::of(&ask.key) else {
                    continue;
                };
                if self.hosts[service as usize].away() {
                    whole = false;
                } else if seen.insert(ask.key.clone()) {
                    asks.entry(service).or_default().push(ask);
                }
            }
            if asks.is_empty() {
                return Ok((rows, whole));
            }
            let asked = asks.into_iter().map(|(s, asks)| self.ask(s, asks));
            for done in futures_util::future::join_all(asked).await {
                done?;
            }
            rows = stored(&self.pool, cards.iter().map(|c| &c.plan)).await?;
        }
        Ok((rows, false))
    }
    /// Ask `service` about `asks`, those not answered meanwhile, and store what it says. What it
    /// does not answer stays open.
    fn ask(&self, service: Service, asks: Vec<Ask>) -> BoxFuture<'_, Result<()>> {
        // Boxed: Wikidata's items ask Commons about their files from within.
        Box::pin(self.ask_one_by_one(service, asks))
    }
    async fn ask_one_by_one(&self, service: Service, asks: Vec<Ask>) -> Result<()> {
        let host = &self.hosts[service as usize];
        let _turn = host.turn.lock().await;
        let keys: Vec<&str> = asks.iter().map(|a| a.key.as_str()).collect();
        let answered: HashSet<String> = sqlx::query_scalar(
            "SELECT key FROM catalogue_enrichment WHERE key=ANY($1) AND retry_at>now()",
        )
        .bind(&keys)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .collect();
        let mut open: VecDeque<Ask> = asks
            .into_iter()
            .filter(|a| !answered.contains(&a.key))
            .collect();
        while !open.is_empty() && !host.away() {
            self.wait(host).await;
            let size = host.state().size.min(open.len());
            // One an opened card's read asks about is its own.
            let (part, _flights): (Vec<Ask>, Vec<Flight>) = open
                .drain(..size)
                .filter_map(|ask| {
                    let flight = self.reader.flight(&ask.key).ok()?;
                    Some((ask, flight))
                })
                .unzip();
            if part.is_empty() {
                continue;
            }
            match self.request(service, &part).await {
                Ok(mut answers) => {
                    host.answered(service.most());
                    let mut db = self.pool.acquire().await?;
                    for ask in part.into_iter().rev() {
                        match answers.remove(&ask.key) {
                            Some(answer) => keep(&mut db, &ask.key, &answer).await?,
                            // Not in this answer: asked again.
                            None => open.push_front(ask),
                        }
                    }
                }
                Err(error) => {
                    let waits = error.is::<crate::resolver::RetryLater>();
                    if part.len() > 1 && !waits {
                        host.halve(part.len());
                        for ask in part.into_iter().rev() {
                            open.push_front(ask);
                        }
                        continue;
                    }
                    host.failed(&error);
                    if waits {
                        return Ok(());
                    }
                    let failed = Err(error);
                    for ask in &part {
                        keep(&mut *self.pool.acquire().await?, &ask.key, &failed).await?;
                    }
                }
            }
        }
        Ok(())
    }
    /// Wait until `host` may be asked, and for the reads of opened cards, which go first.
    async fn wait(&self, host: &Host) {
        let next = host.state().next;
        tokio::time::sleep_until(next).await;
        let opened = async {
            while self.reader.asking() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let _ = tokio::time::timeout(PATIENCE, opened).await;
    }
    /// One request to `service` about `part`: the answers by key, for some of them at least.
    async fn request(
        &self,
        service: Service,
        part: &[Ask],
    ) -> Result<HashMap<String, Result<Answer>>> {
        // One of Wikidata's or Commons' takes the same way as many: a busy one is told from a
        // failure, and an item's file waits for Commons' turn here.
        let many = matches!(service, Service::Commons | Service::Wikidata);
        if let ([ask], false) = (part, many) {
            return Ok(HashMap::from([(
                ask.key.clone(),
                Ok(self.reader.ask(ask).await?),
            )]));
        }
        let values: Vec<String> = part
            .iter()
            .filter_map(|a| Some(a.key.split_once(':')?.1.to_owned()))
            .collect();
        let answers: Vec<(String, Result<Answer>)> = match service {
            Service::Commons => self.files(&values).await?,
            Service::Wikidata => self.items(&values).await?,
            Service::Isbn => self.isbns(&values).await?,
            Service::OpenLibrary => self.records(&values).await?,
            Service::Apple => self.shows(&values).await?,
            Service::CoverArt | Service::Films => anyhow::bail!("asked one at a time"),
        };
        anyhow::ensure!(!answers.is_empty(), "an answer about nothing asked");
        let kind = part[0].key.split(':').next().unwrap_or_default();
        let named = answers.into_iter().map(|(v, a)| (format!("{kind}:{v}"), a));
        Ok(named.collect())
    }
    async fn files(&self, names: &[String]) -> Result<Vec<(String, Result<Answer>)>> {
        let width = self.config().web.music_image_width;
        let egress = &self.reader.cx.egress;
        let mut files =
            wikimedia::credited_images(egress, names, width, CARD, patience(names)).await?;
        // Asked about alone and told about another: nothing verifies the file.
        if let ([name], true) = (names, files.is_empty()) {
            files.insert(name.clone(), Found::Missing);
        }
        Ok(files
            .into_iter()
            .map(|(name, found)| (name, file_answer(found)))
            .collect())
    }
    /// Wikidata items, with their images' files read from Commons.
    async fn items(&self, qids: &[String]) -> Result<Vec<(String, Result<Answer>)>> {
        let egress = &self.reader.cx.egress;
        let read = crate::hubs::wikidata::entities_once(egress, qids, patience(qids)).await;
        let answer = match (read, qids) {
            // An item over the cap is no answer, as when its card is opened.
            (Err(error), [qid]) if crate::resolver::egress::over_cap(&error) => {
                return Ok(vec![(qid.clone(), Ok(Answer::default()))]);
            }
            (read, _) => read?,
        };
        // It names the one ID it does not know, and answers about none.
        if let Some(unknown) = answer["error"]["id"].as_str() {
            let unknown = qids.iter().filter(|q| *q == unknown);
            return Ok(unknown
                .map(|q| (q.clone(), Ok(Answer::default())))
                .collect());
        }
        let mut items = crate::lookups::items(answer)?;
        let files: HashMap<String, String> = items
            .iter()
            .filter_map(|(qid, (raw, _))| Some((qid.clone(), item_file(raw)?)))
            .collect();
        let read = self.item_files(files.values().cloned().collect()).await?;
        let answers = qids.iter().map(|qid| {
            let Some((raw, item)) = items.remove(qid) else {
                return (qid.clone(), Ok(Answer::default()));
            };
            let file = match files.get(qid) {
                // Two items may name one file.
                Some(file) => match read.get(file) {
                    Some(image) => Ok(Answer {
                        image: image.clone(),
                        ..Default::default()
                    }),
                    None => Err(anyhow::anyhow!("Commons did not answer")),
                },
                None => Ok(Answer::default()),
            };
            (qid.clone(), Ok(item_answer(&raw, &item, file)))
        });
        Ok(answers.collect())
    }
    /// What Commons says about the files of items' images, asked and stored as a card's own file
    /// is: each with its image, if it may be shown. A file it did not answer about is left out.
    async fn item_files(
        &self,
        files: BTreeSet<String>,
    ) -> Result<HashMap<String, Option<(String, Option<Credit>)>>> {
        let asks = files.into_iter().map(|file| Ask {
            key: format!("commons:{file}"),
            type_name: String::new(),
        });
        let asks: Vec<Ask> = asks.filter(|a| a.key.len() <= 512).collect();
        if asks.is_empty() {
            // Not a wait for Commons' turn.
            return Ok(HashMap::new());
        }
        let keys: Vec<String> = asks.iter().map(|a| a.key.clone()).collect();
        self.ask(Service::Commons, asks).await?;
        let rows: Vec<(String, Option<String>, Option<Value>)> = sqlx::query_as(
            "SELECT key,image,image_credit FROM catalogue_enrichment WHERE key=ANY($1) AND (image IS NOT NULL OR (failures=0 AND retry_at>now()))",
        )
        .bind(&keys)
        .fetch_all(&self.pool)
        .await?;
        let read = rows.into_iter().filter_map(|(key, image, credit)| {
            let file = key.strip_prefix("commons:")?.to_owned();
            let image = match image {
                // Never without its credit.
                Some(image) => Some((image, Some(serde_json::from_value(credit?).ok()?))),
                None => None,
            };
            Some((file, image))
        });
        Ok(read.collect())
    }
    /// The JSON at `url`, asked for as `options` say.
    async fn json(&self, url: &str, options: FetchOptions) -> Result<Value> {
        let egress = &self.reader.cx.egress;
        let options = FetchOptions {
            request_deadline: Some(REQUEST),
            body_cap: Some(egress.config().hub_body_bytes),
            ..options
        };
        let fetched = egress.fetch_with(url, &options).await?;
        crate::resolver::busy(&fetched, "catalogue_image_busy")?;
        anyhow::ensure!(fetched.status == 200, "status {}", fetched.status);
        Ok(serde_json::from_slice(&fetched.body)?)
    }
    async fn isbns(&self, isbns: &[String]) -> Result<Vec<(String, Result<Answer>)>> {
        let url = books::isbns_request(isbns);
        let answer = self.json(&url, FetchOptions::json()).await?;
        anyhow::ensure!(answer.is_object(), "no editions");
        let read = isbns.iter().map(|isbn| {
            let record = &answer[format!("ISBN:{isbn}")]["details"];
            let read = one(record, |status, body| {
                edition_answer(&books::Book::Isbn(isbn.clone()), status, body)
            });
            (isbn.clone(), read)
        });
        Ok(read.collect())
    }
    /// Open Library's editions and works by their own IDs (`edition:OL1M`, `work:OL1W`).
    async fn records(&self, ids: &[String]) -> Result<Vec<(String, Result<Answer>)>> {
        let page = |id: &str| match id.split_once(':') {
            Some(("edition", id)) => format!("/books/{id}"),
            Some((_, id)) => format!("/works/{id}"),
            None => String::new(),
        };
        let pages: Vec<String> = ids.iter().map(|id| page(id)).collect();
        let url = books::records_request(&pages);
        let answer = self.json(&url, FetchOptions::json()).await?;
        anyhow::ensure!(answer["result"].is_object(), "no records");
        let read = ids.iter().zip(&pages).map(|(id, page)| {
            let read = one(&answer["result"][page], |status, body| {
                match id.split_once(':') {
                    Some(("edition", id)) => {
                        edition_answer(&books::Book::Edition(id.to_owned()), status, body)
                    }
                    Some(("work", id)) => work_answer(id, status, body),
                    _ => Ok(Answer::default()),
                }
            });
            (id.clone(), read)
        });
        Ok(read.collect())
    }
    async fn shows(&self, ids: &[String]) -> Result<Vec<(String, Result<Answer>)>> {
        let shows: Vec<u64> = ids.iter().filter_map(|id| apple_show(id)).collect();
        let storefront = &self.config().also_on.apple_storefront;
        let url = podcasts::shows_request(&shows, storefront);
        let answer = self.json(&url, also_on::itunes_api::options()).await?;
        let results = answer["results"].as_array().cloned();
        let results = results.ok_or_else(|| anyhow::anyhow!("no results"))?;
        let read = ids.iter().map(|id| {
            let show = apple_show(id);
            let own = results
                .iter()
                .filter(|r| show.is_some() && r["collectionId"].as_u64() == show);
            // As the lookup of this show alone answers.
            let own = json!({"results": own.collect::<Vec<_>>()});
            let read = one(&own, |status, body| {
                show_answer(show.unwrap_or_default(), status, body)
            });
            (id.clone(), read)
        });
        Ok(read.collect())
    }

    fn walked(&self) -> std::sync::MutexGuard<'_, BTreeMap<(&'static str, usize), [i64; 2]>> {
        self.walked.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Count the cards of `lane` its walk is done with.
    fn count(&self, lane: usize, cards: &[Unfilled], rows: &HashMap<String, Stored>) {
        let mut walked = self.walked();
        for card in cards {
            let Some(catalogue) = card.walked else {
                continue;
            };
            let [read, pictured] = walked.entry((catalogue, lane)).or_default();
            *read += 1;
            *pictured += i64::from(card.has_image(rows, self.config()));
        }
        let mut sums: BTreeMap<&str, [i64; 2]> = BTreeMap::new();
        for ((catalogue, _), [read, pictured]) in walked.iter() {
            let sum = sums.entry(catalogue).or_default();
            sum[0] += read;
            sum[1] += pictured;
        }
        for (catalogue, [read, pictured]) in sums {
            crate::telemetry::catalogue_images_walked(catalogue, read, pictured);
        }
    }
}
/// The longest a request about `asked` takes: one identifier alone gets as long as an opened
/// card's, for an item of many megabytes.
fn patience(asked: &[String]) -> Duration {
    if asked.len() == 1 {
        READS_LIMIT
    } else {
        REQUEST
    }
}
/// `read` of one record of an answer about many, as its own request's answer: 404 without it.
fn one(record: &Value, read: impl FnOnce(u16, &[u8]) -> Result<Answer>) -> Result<Answer> {
    match record {
        Value::Null => read(404, b""),
        record => read(200, &serde_json::to_vec(record)?),
    }
}
