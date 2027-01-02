# Pinakes monitoring

Scrape `/metrics` on the separate admin listener (`admin_listen`, default
`127.0.0.1:9090`), meant for a local Prometheus or agent. A bind that is not loopback
(wildcard IPv4/IPv6 binds included) requires `admin_token` (`PINAKES__ADMIN_TOKEN`), and
startup logs a warning for it. With a token set, every admin request, `/metrics` included,
needs `Authorization: Bearer <token>` (in Prometheus, `authorization: {credentials_file: …}`);
terminate TLS at the network edge. The listener answers only a `Host` that is `localhost`, an IP
address or a name in `admin_hosts` (421 otherwise): a Prometheus that scrapes it by a name, such as
`pinakes:9090` from another container, needs `admin_hosts = ["pinakes"]`.

```yaml
scrape_configs:
  - job_name: pinakes
    static_configs:
      - targets: ['127.0.0.1:9090']
rule_files:
  - /path/to/pinakes/ops/alerts.yml
```

Import `grafana/pinakes.json` and select a Prometheus datasource. The nine panels
show ingestion lag, fetch outcomes, changes by class, canaries, queue depth,
overdue refreshes, provider key refusals, catalogue cards and the update lag of the catalogues
that are on. Grafana contact points remain operator configuration. Route only
`severity=critical` (`IngestionStalled`, `MetricsMissing`, `IngestPanics`, `ApiErrors`) to paging;
other rules are warning/info.
No messages are sent or contact points provisioned by these files.

| Series | Meaning |
| --- | --- |
| `pinakes_ingest_lag_lines` | Observed Nexus length minus committed cursor |
| `pinakes_ingest_last_success_timestamp_seconds` | Last applied Nexus poll |
| `pinakes_ingest_epoch_resets_total` | Persistent epoch/truncation rebuild count |
| `pinakes_ingest_panics_total` | Polls whose batch work panicked outside a feed line; the cursor holds until it is fixed |
| `pinakes_ingest_rejected_total{reason}` | Skipped feed lines from committed batches; fixed reasons `unknown_kind`, `malformed`, `author`, `label`, `object_path`, `timestamp`, `uri`, `never_fetched` (a post in a namespace Pinakes never fetches: `social`, `pubky.app`, decoded), `collection_items` (a new item of a collection post that already holds 100), `panic`; resets on daemon restart |
| `pinakes_fetch_total{source,mode,outcome}` | Actual upstream requests; outcomes ok, not_modified, missing, unreachable, blocked, rate_limited, error, drift |
| `pinakes_fetch_duration_seconds{source}` | Network/body duration histogram, excluding worker rate waits |
| `pinakes_changes_total{source,class}` | Persistent accepted change counts, unaffected by retention |
| `pinakes_feed_held_total{source}` | Persistent quarantined container snapshots |
| `pinakes_source_cursor_resets_total{source}` | Persistent upstream resets |
| `pinakes_source_last_success_timestamp_seconds{source}` | Last successful upstream fetch |
| `pinakes_canary_ok{source}` | Latest executed canary result, 0/1 |
| `pinakes_canary_fields_missing{source}` | Missing declared fields in the last canary |
| `pinakes_canary_consecutive_failures{source}` | Failed canary runs in a row, kept across restarts, so an alert counts runs, not scrapes |
| `pinakes_queue_depth{resolver,state}` | Jobs due (`pending`), currently leased or dead. Pending is counted by the claim's own condition: future refreshes are not in it, and neither is a derived link whose derivation has ended and that nobody references (it is not read while nothing keeps it, and stays until its cleanup). The rows of a route that is switched off (`[web]`, `[pubky]`, `[geo]` or `[osm]` with `enabled = false`) are counted: ingestion still stores that route's links, and no worker claims them |
| `pinakes_refresh_overdue{resolver}` | Non-final resources past refresh time, including failed jobs but excluding dead letters. A link never read has no refresh time and is not counted here: it is `pending` in `pinakes_queue_depth` |
| `pinakes_group_budget_resources{state}` | Resources whose last grouping run parked a key that alone exceeded the work cap (`parked`), stopped on the run cap and retries hourly (`stopped`), or settled after 24 stopped runs on unchanged input (`settled`) |
| `pinakes_search_index_last_pass_timestamp_seconds` | When the text index opened, then its last pass that read its queues without an error (0 until the index is open), so passes that fail from the start stall it too; `SearchIndexStalled` fires 10 minutes after it |
| `pinakes_search_index_open` | 1 once the text index is open, 0 while it is built or cannot be; `SearchIndexClosed` fires after 30 minutes at 0 |
| `pinakes_search_index_queue{queue}` | The span of sequence numbers each text-index queue holds, not yet read by a pass: `resources` (`search_index_queue`) and `catalogue` (`search_index_catalogue_queue`), at each metrics refresh: the rows waiting, or more where a pass read rows out of order |
| `pinakes_search_index_reread_cards{catalogue}` | Cards of a catalogue the text index has read again so far after the catalogue's first full import; 0 when no re-read runs |
| `pinakes_search_index_busy_total{reason}` | Text searches answered 503 because the text index was busy: `turn` (no free turn of `limits.search_index_searches` within `limits.search_index_budget_ms`), `budget` (the search ran past it) or `share` (a turn was free, but its client address ran half the turns while another client waited); alert `TextSearchBusy` past ten in ten minutes for ten minutes |
| `pinakes_search_heavy_busy_total{reason}` | Facet, trending and related searches answered 503 because their turns were taken: `turn` (none of `limits.search_heavy_searches` free within `limits.search_heavy_wait_ms`) or `share` (a turn was free, but its client address ran half the turns while another client waited); alert `HeavySearchBusy` past ten in ten minutes for ten minutes |
| `pinakes_search_plain_busy_total{reason}` | Searches whose page Postgres reads whole outside a text-search turn answered 503: `turn` (none of `limits.search_plain_reads` free within `limits.search_heavy_wait_ms`), `share` (a turn was free, but its client address ran half of them while others waited) or `timeout` (a page read with no text-search turn ran past the statement timeout, 5 s). Many `timeout` mean a filter reads too much for its page |
| `pinakes_lookup_busy_total{reason}` | Batch lookups (`POST /v1/resources/lookup`, `/v1/changes/lookup`, `/v1/occurrences/lookup`) and pages of a feed's occurrences (`GET /v1/resources/{id}/occurrences`) answered 503 for want of a turn of `limits.search_plain_reads`: `turn` (none free within `limits.search_heavy_wait_ms`) or `share` (a turn was free, but its client address ran half of them while others waited) |
| `pinakes_search_prefix_total{result}` | Search pages by activity or newest reference without text, facets or other ranking read first from a prefix of the best ranked resources (`limits.search_prefix_rows`). Filtered pages too, from `limits.search_prefix_filtered_from` scored resources on; there a filtered page whose prefix missed may read a larger one, `limits.search_prefix_filtered_rows`: `held` (a prefix held the page) or `missed` (a larger prefix or the whole read followed), counted per prefix read. A walk misses on the page where the scored resources end, and where more resources than a prefix tie at the cursor's rank; a filtered page misses where its filter matches few of the best ranked |
| `pinakes_background_failures_total{loop}`, `pinakes_background_last_success_timestamp_seconds{loop}` | Failed passes of each background loop, and when it last finished one without an error (0 until it has); each loop's series from the start. The loops: `grouping`, `catalogue_sweep`, `catalogue_joins`, `catalogue_extras`, `catalogue_counts`, `catalogue_images`, `also_on`, `same_event` and `same_recording` and their hourly `*_sweep`, the hourly maintenance steps (`retention`, `cleanup`, `osm_prune`, `also_on_prune`, `catalogue_images_prune`, `refill`, `unhint`), the minutely `search_fold` and `suppression` (takes down what an order missed), and `osm_dump`. A failed pass logs a warning and is tried again. `BackgroundLoopFailing` fires for a loop that has failed and finished no pass for 25 minutes, `HintSweepFailing` for an hourly hint sweep after an hour and a quarter (plus 10 minutes), `MaintenanceStepFailing` for a maintenance step that failed three passes in a row (two after a start), `OdblDumpFailing` for a dump that failed for 25 minutes and wrote no file, `CatalogueCountsFailing` for type counts that failed and finished no pass for two hours after a start, four after a pass (a count stopped at its ten minutes is tried again after a hundred); one failure that a later pass makes good fires none |
| `pinakes_api_requests_total{route="/v1/map/clusters",status="503"}` | Map cluster counts answered 503: all four turns taken, the client holding its two, or a view too wide for its filter past `limits.map_cluster_timeout_ms`; alert `MapClustersBusy` past ten in ten minutes for ten minutes |
| `pinakes_map_clusters_busy_total{reason}` | The same 503s by why: `turns` (all four taken), `share` (the client's two taken), `timeout` (past `limits.map_cluster_timeout_ms`) |
| `pinakes_group_key_conflict_resources` | Resources whose last grouping run refused a join that would put two MusicBrainz IDs, Q-ids or Discogs IDs of one kind in a group (usually a wrong ID on a hub) |
| `pinakes_resources{resolver,status}` | Current resource totals |
| `pinakes_api_panics_total` | API requests (public or admin listener) whose handler panicked and were answered 500 |
| `pinakes_api_requests_total{listener,route,status}` | Requests answered, by listener (`public`, `admin`), route and status. The route is the path template (`/v1/resources/{id}`), `unmatched` for a path no route has; never the path asked. A 429 of the per-address budget and a 504 of `limits.request_timeout_secs` are counted. A tool call on `/mcp` counts once, there: the REST routes it calls are not counted again |
| `pinakes_api_request_duration_seconds{listener,route}` | Time from a request to its response's head (a streamed body, the dump, is not in it) |
| `pinakes_metrics_refresh_failures_total` | Scrapes whose read of the database failed or took over 8 seconds (one second less than `limits.request_timeout_secs` when that is shorter): `/metrics` still answered, with the database gauges it could not read at their last values. The queue's gauges (`pinakes_queue_depth`, `pinakes_refresh_overdue`) are read last, by a statement of their own: when that alone fails, the others (resources, canaries, ingestion lag and last success, groups, previews) are fresh and only the queue's are stale, with no series at all before their first read. Until the other gauges have been read once, `/metrics` answers 503 instead |
| `pinakes_preview_refused_total{limit}` | New previews `POST /v1/resolve` refused: `instance` (503, the hourly capacity `limits.preview_new_per_hour` taken) or `client` (429, one address's share `limits.preview_new_per_client_per_hour`, when set) |
| `pinakes_preview_backlog` | Resources nothing ever referenced (only previewed), each kept for `limits.preview_grace_hours`; derived children and venues are not counted |
| `pinakes_discovery_decisions_total{kind,decision}` | Optional metadata discovery decisions (a request may come from cache) |
| `pinakes_resolution_deferred_total{reason}` | Resolutions put off without a charged attempt, by reason: `missing_unconfirmed` (a missing answer, or a social page without its tags on a card that says more, waiting for the fetch that confirms it) |
| `pinakes_after_save_failures_total{resolver}` | Saved cards whose steps after the save failed (the alias its page names, an episode's pages), by resolver; the base routes' and each running resolver's series are at 0 from the start. The card stays as saved and no attempt is charged, so the link never dead-letters. A card saved `ok` is read again in full within `limits.max_backoff_secs` (an event platform's slower cadence, where it has one), so the step runs again; any other waits for its own next read. A steady rise is a step that fails every time; the log line `a step after the save failed` names the resource each time |
| `pinakes_also_on_service_errors_total{service,class}` | Failed also-on requests to a service (`wikidata`, `itunes`, `tidal`, `crossref`, …), by error class; the lookup goes on without that service |
| `pinakes_also_on_recording_key_conflicts_total{source}` | Also-on runs that keyed a recording another source keys differently on the same resource, by source; both keys stay and the resource joins no recording group |
| `pinakes_catalogue_cards{catalogue}` | Cards each catalogue holds (`wikidata`, `musicbrainz`, `osm`, `openalex`, `podcastindex`, `tranco`, `software`, `gleif`, `openfoodfacts`); every catalogue's series is at 0 from the start |
| `pinakes_catalogue_joins_total{catalogue,outcome}` | Shared links built from a catalogue card (`built`: joined, or built again after their card changed), given back to the fetch queue (`released`: their card was removed or its catalogue is off) and not built because the card makes no valid card (`invalid`: the link is fetched instead), by catalogue; every catalogue's series at 0 from the start |
| `pinakes_catalogue_homepage_reads_total{outcome}` | The Tranco catalogue's homepage reads by outcome: `ok` (a card), `robots` (a robots.txt on the way says no), `wall`, `not_html`, `status` (a 4xx), `busy` (a 429 or 5xx), `unreached`, `deferred` (the egress gave no turn within two seconds: nothing read) and `other` (a redirect off the site, or no name) ([Tranco](../docs/sources/tranco_catalogue.md)) |
| `pinakes_catalogue_homepage_reads_waiting` | Whether the Tranco catalogue's homepage reads wait for a large catalogue's first or running full import (1) or not (0). Alert `CatalogueHomepageReadsStalled` when no read has found a page (`outcome="ok"`) for six hours while sites are due, this is 0 and Tranco is on |
| `pinakes_catalogue_join_errors_total{stage}` | Failed catalogue joins and extras reads, by where they ran (`referenced`, `before_fetch`, `drain`, `extras`, which also counts a summary Wikipedia didn't answer); each series at 0 from the start. Each is tried again: a fetch, a later check. Alert `CatalogueJoinErrors` past ten joins an hour for an hour |
| `pinakes_catalogue_backlog{queue}`, `pinakes_catalogue_backlog_age_seconds{queue}` | Catalogue join checks (`joins`, `catalogue_join_due`), extras reads (`extras`, `catalogue_extras`) and Tranco homepage reads (`homepages`, `catalogue_site`) due now, and how long the oldest has been due. Alert `CatalogueJoinsBehind` past six hours of joins; extras follow Wikipedia's pace and lag after a first import by design; homepages wait for the large catalogues' first imports and take about two days for a first pass, so the `homepages` age grows by design during a first pass; a stall is no page read while sites are due (alert `CatalogueHomepageReadsStalled`). The `homepages` count stops at 100,000 (a bounded count per scrape) |
| `pinakes_catalogue_enabled{catalogue}` | Whether the catalogue is on (1) or off (0) in the configuration the daemon started with |
| `pinakes_catalogue_catching_up{catalogue}` | Whether the catalogue's updates catch up after a full import whose data was already behind (1) or not (0): `import: true` in its state row's position (Wikidata after a dump import, until it is less than an hour behind). `CatalogueUpdateLag` holds back meanwhile, up to five days past the allowed lag |
| `pinakes_catalogue_refused{catalogue}` | Whether the catalogue's importer refused what it read (a dump, a file, a change file, an update's window) and waits for something newer (1) or not (0): `refused` in its state row's position, read from the catalogue's own files (`refused_source` null) with the configured `limit` (`refused_limit`), until a newer version is applied, a full import reads it again or `pinakesd catalogue clear-refusal` clears it; a refused trial by hand from another source (`--from`) or with another `--limit` is not counted. Alert `CatalogueDumpRefused` after an hour |
| `pinakes_catalogue_items_skipped_total{catalogue,reason}` | Items or labels an importer left out of the catalogue (each also in the log; Wikidata's, MusicBrainz's and OpenAlex's, each series at 0 from the start): `over_cap` (Wikidata: a changed item whose answer alone is over the API cap: its card stays as it was until it changes again), `bad_line` and `oversized_line` (dump or file lines that don't parse or are over the line cap: Wikidata 32 MB, MusicBrainz 128 MiB, OpenAlex 8 MiB), `label_dropped` and `pending_dropped` (past the import's label caps). Alert `CatalogueItemsSkipped` on `over_cap`: see the runbook "A Wikidata import that keeps failing" |
| `pinakes_catalogue_needs_contact{catalogue}` | Whether the catalogue is on but its importer does not start for want of `http.contact` (1) or not (0): MusicBrainz, OpenStreetMap, Wikidata, OpenAlex, Podcast Index, software and Tranco |
| `pinakes_catalogue_last_import_timestamp_seconds{catalogue}` | When its last full import finished; 0 before the first |
| `pinakes_catalogue_last_update_timestamp_seconds{catalogue}` | When its last update finished; 0 before the first |
| `pinakes_catalogue_update_lag_seconds{catalogue}` | Seconds its cards are behind upstream: since `upstream_at`, the upstream time of the data its last finished run left (a dump's date, the last change applied); 0 before its first full import has finished. An update that finds nothing new doesn't lower it (Wikidata's does: it reads the changes by time, and logs a warning for a window of ten minutes or more without one) |
| `pinakes_catalogue_max_update_lag_seconds{catalogue}` | How far behind upstream its cards may fall before `CatalogueUpdateLag` fires: its source's publication rhythm with a margin (2 days for Wikidata, OpenStreetMap, Tranco and the package registries; 5 for MusicBrainz; 9 for Podcast Index; 100 for OpenAlex) |
| `pinakes_catalogue_image_answers_total{kind,result}` | Identifiers of catalogue cards an open database was asked about, for opened cards and the background fill, by kind (`commons`, `imdb`, `isbn`, `mb`, `openlibrary`, `podcast`, `wikidata`) and result (`image`, `none`, `failed`) |
| `pinakes_catalogue_image_cards{catalogue,state}` | Best known cards of each catalogue the background image fill has gone through (`read`) and those with an image (`image`), in its walk under way or its last one |
| `pinakes_catalogue_image_shown_waiting` | Catalogue cards a search or a lookup showed without an image that wait for the background image fill |
| `pinakes_catalogue_waiting_for_turn{catalogue}` | 1 while its full import waits for another large catalogue's full import (one runs at a time), else 0 |
| `pinakes_catalogue_waiting_seconds{catalogue,reason}` | How long the catalogue's importer task has waited for one reason, in seconds: `turn` (the large-import turn), `disk` (free disk under `catalogues.dir`), `other` (a setting its run needs); 0 while it doesn't wait for it, and while a run goes on (a run that starts ends the wait, so one that then fails counts nothing from before it; a step that fails before its run starts keeps the count going; another reason starts it again). Set by the task at each of its checks (every minute for the turn, every ten minutes for the disk), counted from when the task began waiting for that reason, which the state row keeps (`waiting_since` in `catalogue_state.position`), so a daemon restart counts on (a catalogue off at a start ends its wait); every series at 0 from the start. Alert `CatalogueWaiting` |
| `pinakes_catalogue_import_errors_total{catalogue}` | Failed import and update runs; kept in the database (`catalogue_state.error_count`), so a restart does not reset it |
| `pinakes_catalogue_cards_total{catalogue,outcome}` | Cards each catalogue's imports and updates wrote, by outcome: `inserted`, `changed`, `unchanged` (a full import's stamp only), `rejected` (refused as invalid by the card checks or the table's) and `removed` (by an update, or as unread at the end of a full import); every series at 0 from the start. Alerts `CatalogueCardsRejected` (over 100 and over a tenth of the cards read refused in an hour) and `CatalogueCardsRemoved` (over 1,000 and over a tenth of the catalogue removed in a day) |
| `pinakes_source_token_refusals_total{source}` | Refusals of the operator's configured key, token or app credentials by its service, as each signals one (a 401; a 403 where the service uses it for a refused key, not GitHub's rate limit; a token endpoint answering anything but 200, 408, 429 or 5xx), never a 429 or 5xx. One series per keyed provider, each at 0 from the start: `courtlistener`, `discogs`, `github`, `osm` (Nominatim's 401 or 403), `podcast_index`, `spotify`, `ticketmaster`, `tidal`, `tmdb` |

Database metric refreshes are cached for 15 seconds. Overdue excludes dead letters. Every source
a running resolver reads has its series from the first scrape: fetch counters at 0, change, held
and reset counters at their stored totals.
Full JSON diagnostics are on the admin `/v1/info`; public info is redacted.

Fetch and API request counters/histograms, ingestion rejection, ingestion panic, API panic,
preview refusal, discovery, resolution deferral, failed step after a save, also-on error,
recording key conflict, metrics refresh failure and token refusal counters reset with the daemon.
Ingestion reset, source, change and catalogue error counters are restored from durable database
state at scrape time. Sources and modes
come from manifests; arbitrary user hostnames do not create metric labels. OSM
lookup with 50 objects counts once; cache hits and local geo parsing count zero.
A response is `drift` when parsing otherwise succeeds but an expected field is
absent. Empty Nominatim lookup results count as missing. Redirects and oEmbed calls
are separate actual requests under the web manifest. Canaries count in fetch totals
and use the same workers and host-rate limiter as ordinary resolutions.

The thresholds are defaults to tune per deployment. `IngestionStalled` has separate
rules for 15 minutes without success and 10 minutes above 1000 lag, avoiding an
extra delay on the first condition. `MetricsMissing` fires when Prometheus has had no Pinakes
series for five minutes (the daemon is down, or the scrape fails), so one failed scrape or a
restart is not reported as stalled ingestion (`reason="no_series"`). Its second rule,
`up{job="pinakes"} == 0` (`reason="target_down"`), fires for each target that has not answered
for five minutes: a Prometheus that scrapes several instances still has the others' series when
one is down. It reads the scrape job's name, `pinakes` above; change the rule when the job has
another name. When the only instance is down both rules fire, one alert each `reason`: group
them by `alertname` in Alertmanager to page once. `MetricsStale` fires when the
scrape answers but the database gauges, or the queue's alone, failed to refresh repeatedly over
fifteen minutes. `CanaryDown` uses the durable failure
streak, not repeated Prometheus scrapes of one failed run. For `FeedHeld`, `CursorReset`,
`SchemaDrift` and `RateLimited`, a new event stays visible for an hour. `WallUp` counts a
source's fetches refused with 401, 403 or 451 (`unreachable`) and those a recognised bot wall
answered (`blocked`). `QueueBacklog` has two rules: refreshes overdue, and jobs due and
unclaimed (`pinakes_queue_depth{state="pending"}`, which holds the links never read). On an
instance that switches a route off, that route's links stay due and its `pending` rule fires
once a thousand have arrived: leave that `resolver` out of the rule there.
`ApiErrors` (critical) is the share of public requests answered 500 or 504, `ApiRateLimited`
the share answered 429; both need twenty requests in five minutes.

`ProviderKeyRefused` (warning) fires when a provider refuses its configured key, one alert per
`source`: the key is mistyped, expired, revoked or its account lost access (Spotify answers 403
while the app owner has no Premium plan). Check or rotate that provider's key
([api-keys](../docs/api-keys.md)); keys are read only at start, so a new key needs a restart.
Spotify, TIDAL, TMDB, Ticketmaster and the podcasts also-on lookups keep asking with the key;
GitHub, CourtListener, Discogs and the Podcast Index card source stop sending a refused key for
an hour (GitHub's, CourtListener's and Podcast Index's links get web cards meanwhile, Discogs
reads without it) and then send it again. So every
provider's alert holds while its key keeps being refused and clears six hours after the last
refusal (a provider that takes a key back, a one-off refusal, or no lookup for that provider in
six hours). A refusal before Prometheus first scrapes a new target is its starting value, so the
alert shows only at the next refusal.

`CatalogueImportFailed` (warning) fires for an hour after a catalogue's import or update run
failed: `pinakesd catalogue status` shows the error, and the run is tried again from its cursor
every ten minutes, so a failure that persists keeps it firing. A dump or file an importer refuses
(its checksums, its shape, an empty read, or what it would remove) fires it once: that run is
abandoned and what it read is not read again until a newer version appears
([a refused dump or file](../docs/operations.md#a-refused-dump-or-file)); `catalogue status` keeps the phase `failed` and the
reason, and `CatalogueUpdateLag` follows if no good dump comes in time
([MusicBrainz](../docs/sources/musicbrainz_catalogue.md#a-dump-that-is-refused)). `CatalogueUpdateLag` (warning)
fires when a catalogue's cards are further behind upstream than its source's publication rhythm
allows (`pinakes_catalogue_max_update_lag_seconds`). Both read only catalogues that are on; a
catalogue that is off raises neither. `CatalogueImportFailed` also fires for a first import that
fails or is refused; `CatalogueUpdateLag` waits for a first finished import. `CatalogueDumpRefused`
(warning) fires once a refusal has stood for an hour and holds until a newer version is applied
or the refusal is cleared, so a
refused first import, which no lag alert covers, keeps alerting. A catalogue that is on
but whose importer can't start (one with an importer but no `http.contact`) raises
neither: its `waiting` in `catalogue status` and `pinakes_catalogue_needs_contact` say so, and
`CatalogueNeedsContact` (warning) fires after an hour of it. `CatalogueFirstImportStalled`
(warning) fires when a catalogue has been on for two days
without a finished import: a wait for free disk or the large-import turn counts no error. On a new host with every large catalogue on,
the large-import turn can hold the planet's first import back for more than two days while
another catalogue's runs: then the alert is expected, and its `waiting` in `catalogue status`
ends with "one large import runs at a time". `CatalogueTurnBlocked` (warning) covers the one
stall that leaves: a large catalogue's full import that keeps failing keeps the large-import turn,
so another large catalogue waits for it. It fires when a catalogue has waited six hours for the
turn while a large catalogue's runs keep failing; fix the failing import's cause, switch it off
(its cut-off import then no longer holds the turn) or `pinakesd catalogue drop` it.
`CatalogueWaiting` (warning) fires for a catalogue that is on whose importer has waited for one
reason for too long (`pinakes_catalogue_waiting_seconds`): over six hours for free disk or a
setting (`disk`, `other`), which never end on their own, and over a week for the large-import turn
(`turn`), which a large import that runs holds for days. A first import that keeps waiting raises
it, as an update's hand-over to a full import does.
`CatalogueItemsSkipped` (warning) fires for a day after an update left a changed item as it was
because its answer alone was over the API cap (`pinakes_catalogue_items_skipped_total`,
`over_cap`): that card misses the change until the item changes again or a full import reads it.

The catalogue rules match their series per `instance` and `job`, so a Prometheus that scrapes
several instances alerts for each on its own: `ops/alerts.test.yml` runs them with two scraped
instances (`promtool test rules`).

Run `scripts/check-ops`: it runs the test that parses the rules and the dashboard and checks
every metric they name, and every fetch outcome a rule matches, against an initialized registry,
then, when promtool is installed, `promtool check rules --lint-fatal` (a lint finding fails) and the rule tests in `ops/alerts.test.yml`. `scripts/test` runs it, so a renamed or unregistered
metric fails CI with or without promtool.
