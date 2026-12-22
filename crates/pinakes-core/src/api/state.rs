//! What every handler shares: the pool, the configuration, the budgets and the cursor key.
use super::*;

/// When each new preview of the last hour was taken and by which client, oldest first: its
/// address as counted (`search_index::share_key`, `AppState::reserve_preview`).
pub(super) type Previews =
    Arc<std::sync::Mutex<std::collections::VecDeque<(Instant, std::net::IpAddr)>>>;
/// A place taken in the instance's hour of new previews. It is given back when dropped, unless
/// kept once the link is stored: a request that fails or is cancelled first frees it.
pub(super) struct PreviewSlot {
    pub(super) previews: Previews,
    pub(super) at: Instant,
    pub(super) by: std::net::IpAddr,
    pub(super) kept: bool,
}
impl PreviewSlot {
    pub(super) fn keep(mut self) {
        self.kept = true;
    }
}
impl Drop for PreviewSlot {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let mut previews = self
            .previews
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(at) = previews
            .iter()
            .rposition(|taken| *taken == (self.at, self.by))
        {
            previews.remove(at);
        }
    }
}
/// The key of `client`'s per-IP budget of the public routes: its address as counted
/// (`search_index::share_key`: an IPv4 address, an IPv6 address's /64).
pub(super) fn api_key(client: std::net::IpAddr) -> String {
    format!("api-ip:{}", crate::search_index::share_key(client))
}
/// A request clock (`AppState::clock`).
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
/// When [`shown_providers`] read, and what it found.
type Shown = (Instant, Vec<model::CreditProvider>);
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Config,
    pub nexus: Nexus,
    pub wake: Arc<Notify>,
    pub metrics: Arc<crate::telemetry::Metrics>,
    pub(super) limiter: Arc<Mutex<HashMap<String, (Instant, usize)>>>,
    /// ODbL dump downloads per client address in the current hour.
    downloads: Arc<Mutex<HashMap<std::net::IpAddr, (Instant, usize)>>>,
    /// When each new preview of the last hour was taken, oldest first: at most
    /// `limits.preview_new_per_hour` for the whole instance.
    previews: Previews,
    pub(super) info_cache: Arc<Mutex<Option<(Instant, Value)>>>,
    /// The providers whose values some stored card holds, and when that was read
    /// ([`shown_providers`]).
    pub(super) shown: Arc<Mutex<Option<Shown>>>,
    pub(crate) cursor_mac: SimpleHmac<blake3::Hasher>,
    /// The request clock for relative times and search cursors; tests set it, the daemon never
    /// does (wall clock).
    pub clock: Option<Clock>,
    /// `api.trusted_proxies`, parsed.
    pub(super) trusted_proxies: Arc<Vec<ipnet::IpNet>>,
    /// Set by the daemon once a background task or worker has ended or the daemon is stopping:
    /// `GET /healthz` then answers 503.
    pub stopping: Arc<std::sync::atomic::AtomicBool>,
    /// The text index a search with `q` reads its candidates from: one in memory, read up before
    /// each search, until the daemon sets its own on disk (`search_index`).
    pub search_index: Arc<crate::search_index::SearchIndex>,
    /// The stored cards of each catalogue by type, as the daemon's task last counted them
    /// (`catalogue::counts`); empty until it has.
    pub type_counts: Arc<crate::catalogue::counts::TypeCounts>,
    /// The turns of heavy searches (`limits.search_heavy_searches`): facets, trending, related.
    pub(crate) heavy_searches: Arc<crate::search_index::Turns>,
    /// The turns of searches whose page Postgres reads whole outside a text turn
    /// (`limits.search_plain_reads`).
    pub(crate) plain_reads: Arc<crate::search_index::Turns>,
    /// `resource_score`'s row estimate and when it was read (`api::scored_at_least`).
    pub(crate) scored: Arc<std::sync::Mutex<Option<(std::time::Instant, f64)>>>,
    /// Asks the open databases for the images of the catalogue cards people open; without it
    /// (tests) a read shows what is stored.
    pub images: Option<crate::catalogue::enrichment::Reader>,
}
impl AppState {
    pub fn new(pool: PgPool, mut config: Config) -> anyhow::Result<Self> {
        config.queue.catalogues = crate::catalogue::join::joinable(&config.catalogues);
        config.queue.osm_catalogue = config.catalogues.enabled(crate::catalogue::Catalogue::Osm);
        let config_catalogues = config.catalogues.enabled_names();
        let mut cursor_key = [0; 32];
        getrandom::fill(&mut cursor_key).context("cursor key entropy unavailable")?;
        let metrics = Arc::new(crate::telemetry::Metrics::new()?);
        metrics.catalogue_switches(&config.catalogues);
        metrics.catalogue_contact(&config);
        let trusted_proxies = Arc::new(config.api.trusted_proxy_nets()?);
        let heavy_searches = crate::search_index::Turns::new(config.search.heavy_searches);
        let plain_reads = crate::search_index::Turns::new(config.search.plain_reads);
        Ok(Self {
            pool,
            trusted_proxies,
            nexus: Nexus::configured(&config)?,
            config,
            wake: Arc::default(),
            metrics,
            limiter: Arc::default(),
            downloads: Arc::default(),
            previews: Arc::default(),
            info_cache: Arc::default(),
            shown: Arc::default(),
            cursor_mac: SimpleHmac::<blake3::Hasher>::new_from_slice(&cursor_key)
                .context("initialize cursor MAC")?,
            clock: None,
            stopping: Arc::default(),
            search_index: {
                let index = crate::search_index::SearchIndex::in_memory();
                index.set_catalogues(&config_catalogues);
                index
            },
            type_counts: Arc::default(),
            heavy_searches,
            plain_reads,
            scored: Arc::default(),
            images: None,
        })
    }
    /// Take one turn of the heavy searches now and keep it until the guard is dropped (tests: a
    /// busy instance).
    #[doc(hidden)]
    #[cfg(any(test, feature = "test-util"))]
    pub fn hold_heavy_search(&self) -> Option<crate::search_index::Turn> {
        self.heavy_searches.hold(None)
    }
    /// Take one turn of the plain reads now and keep it until the guard is dropped (tests: a
    /// busy instance).
    #[doc(hidden)]
    #[cfg(any(test, feature = "test-util"))]
    pub fn hold_plain_read(&self) -> Option<crate::search_index::Turn> {
        self.plain_reads.hold(None)
    }
    /// Now, for relative times and search cursors.
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.as_ref().map_or_else(Utc::now, |clock| clock())
    }
    /// `cost` units of each of `keys`' budgets for this minute, or 429 with `message` when one has
    /// too few left; the start of the first key's minute (its entry, for [`AppState::refund`]).
    pub(super) async fn budget(
        &self,
        keys: &[(String, usize)],
        capacity: usize,
        message: &str,
        cost: usize,
    ) -> Result<Instant, ApiError> {
        let mut limits = self.limiter.lock().await;
        limits.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
        if keys.iter().any(|(key, limit)| {
            limits.get(key).map_or(0, |(_, n)| *n).saturating_add(cost) > *limit
        }) {
            return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, message.into()));
        }
        for (key, _) in keys {
            // Memory is bounded by eviction. At >10,000 distinct clients a minute this is
            // intentionally fail-open for evicted entries, not a global quota. Callers key a
            // client by `search_index::share_key` (an IPv6 address by its /64), so rotating
            // through the addresses of one /64 neither multiplies a budget nor fills the map.
            if !limits.contains_key(key) && limits.len() >= capacity {
                if let Some(oldest) = limits
                    .iter()
                    .filter(|(k, _)| !keys.iter().any(|(key, _)| key == *k))
                    .min_by_key(|(_, v)| v.0)
                    .map(|(k, _)| k.clone())
                {
                    limits.remove(&oldest);
                }
            }
            limits
                .entry(key.clone())
                .or_insert_with(|| (Instant::now(), 0))
                .1 += cost;
        }
        Ok(keys
            .first()
            .and_then(|(key, _)| limits.get(key))
            .map_or_else(Instant::now, |(at, _)| *at))
    }
    /// Gives `units` of what [`AppState::budget`] took for `key` back, into the minute that
    /// started `at` only: once that minute has ended, the units stay spent.
    pub(super) async fn refund(&self, key: &str, at: Instant, units: usize) {
        if let Some((started, spent)) = self.limiter.lock().await.get_mut(key) {
            if *started == at {
                *spent = spent.saturating_sub(units);
            }
        }
    }
    /// `cost` units of the per-IP budget of the public routes for `ip` (counted as
    /// [`api_key`]): what a request that does not pass `public_budget` costs (an MCP tool's call
    /// to Nexus).
    pub(crate) async fn charge(&self, ip: std::net::IpAddr, cost: usize) -> Result<(), ApiError> {
        self.budget(
            &[(api_key(ip), self.config.api.requests_per_minute)],
            self.config.api.cache_capacity,
            "API rate limit exceeded",
            cost,
        )
        .await
        .map(drop)
    }
    /// One ODbL dump download for `ip` (counted as `search_index::share_key`) in its current
    /// hour, at most `limits.osm_dump_downloads_per_hour`.
    pub(super) async fn download_budget(&self, ip: std::net::IpAddr) -> Result<(), ApiError> {
        let ip = crate::search_index::share_key(ip);
        let hour = Duration::from_secs(3600);
        let mut downloads = self.downloads.lock().await;
        downloads.retain(|_, (at, _)| at.elapsed() < hour);
        if !downloads.contains_key(&ip) && downloads.len() >= self.config.api.cache_capacity {
            if let Some(oldest) = downloads.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| *k) {
                downloads.remove(&oldest);
            }
        }
        let (_, count) = downloads.entry(ip).or_insert_with(|| (Instant::now(), 0));
        if *count >= self.config.osm.dump_downloads_per_hour {
            return Err(ApiError(
                StatusCode::TOO_MANY_REQUESTS,
                "dump download limit exceeded".into(),
            ));
        }
        *count += 1;
        Ok(())
    }
    /// A place for one new preview from `by` (counted as `search_index::share_key`) in the
    /// instance's hour; or the refusal and the seconds until a place frees: 429 when `by` has
    /// taken its share, 503 when the hour is full.
    pub(super) fn reserve_preview(
        &self,
        by: std::net::IpAddr,
    ) -> Result<PreviewSlot, (StatusCode, u64)> {
        let by = crate::search_index::share_key(by);
        let hour = Duration::from_secs(3600);
        let wait = |at: &Instant| hour.saturating_sub(at.elapsed()).as_secs().max(1);
        let mut previews = self
            .previews
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while previews.front().is_some_and(|(at, _)| at.elapsed() >= hour) {
            previews.pop_front();
        }
        let own: Vec<&Instant> = previews
            .iter()
            .filter(|(_, taker)| *taker == by)
            .map(|(at, _)| at)
            .collect();
        let share = self.config.preview_new_per_client_per_hour;
        if share > 0 && own.len() >= share {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                own.first().map_or(1, |at| wait(at)),
            ));
        }
        if previews.len() >= self.config.preview_new_per_hour {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                previews.front().map_or(1, |(at, _)| wait(at)),
            ));
        }
        let at = Instant::now();
        previews.push_back((at, by));
        Ok(PreviewSlot {
            previews: self.previews.clone(),
            at,
            by,
            kept: false,
        })
    }
    /// One preview request of `ip` (counted as `search_index::share_key`) and of the link `id`
    /// in their minutes.
    pub(super) async fn preview_budget(
        &self,
        ip: std::net::IpAddr,
        id: &str,
    ) -> Result<(), ApiError> {
        self.budget(
            &[
                (
                    format!("preview-ip:{}", crate::search_index::share_key(ip)),
                    self.config.preview.requests_per_minute,
                ),
                (
                    format!("uri:{id}"),
                    self.config.preview.uri_requests_per_minute,
                ),
            ],
            self.config.preview.cache_capacity.max(2),
            "preview rate limit exceeded",
            1,
        )
        .await
        .map(drop)
    }
}
