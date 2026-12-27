use crate::{
    catalogue::enrichment,
    config::Config,
    forms::{present, unspaced_script, word_char},
    lookups::{service_site, site},
    model::{self, ResourceMeta},
    nexus::Nexus,
    osm_dump::{
        OsmDumpImportedPlace, OsmDumpLine, OsmDumpNotice, OsmDumpPlace, OsmDumpRemoved,
        OsmDumpRename, OsmDumpSuccessor,
    },
    store,
};
use anyhow::Context;
use axum::{
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use chrono::{DateTime, Utc};
use hmac::{KeyInit, Mac, SimpleHmac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    ops::ControlFlow,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Notify};
use utoipa::{IntoParams, OpenApi, ToSchema};

mod card;
mod collections;
mod cursor;
mod episodes;
mod error;
mod music_identity;
mod occurrences;
mod state;
mod suppressions;

pub use card::{
    AlsoOn, Because, Card, Details, GroupRef, OccurrenceKey, OrganizerRef, Replaced,
    ResourceDetail, SameEvent, VenueRef,
};
use cursor::{open, seal};
pub use error::ApiError;
pub use state::{AppState, Clock};

/// The API's pool: 10 connections, each statement cut at 5 s, and no JIT. The search statements
/// are planned near PostgreSQL's JIT threshold, where compiling their expressions takes longer
/// than the query itself.
pub fn pool_options() -> sqlx::postgres::PgPoolOptions {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(5))
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = '5s'")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query("SET jit = off").execute(&mut *conn).await?;
                Ok(())
            })
        })
}
/// The address of a public request's client. Its per-IP budgets, its ODbL dump downloads and its
/// share of the hour's new previews count it as `search_index::share_key` (an IPv6 address by its
/// /64). Set by the per-IP budget layer for every public request ([`client_address`]); an MCP
/// tool's requests carry their MCP request's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientAddr(pub std::net::IpAddr);
impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ClientAddr {
    type Rejection = ApiError;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, ApiError> {
        parts
            .extensions
            .get::<ClientAddr>()
            .copied()
            .ok_or_else(|| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "missing client address".into(),
                )
            })
    }
}
/// The client of a request from `peer`: `peer` itself, unless it is one of `trusted` (the
/// operator's reverse proxies, `api.trusted_proxies`). From a trusted proxy it is the right-most
/// `X-Forwarded-For` entry that is not itself a trusted proxy: each proxy appends the address it
/// was connected from, so the entries left of it are whatever the client sent and are never
/// read. With no such entry (no header, every entry a trusted proxy, or one that is no address)
/// the client is `peer`.
pub fn client_address(
    peer: std::net::IpAddr,
    headers: &HeaderMap,
    trusted: &[ipnet::IpNet],
) -> std::net::IpAddr {
    let peer = peer.to_canonical();
    let is_trusted = |ip: &std::net::IpAddr| trusted.iter().any(|net| net.contains(ip));
    if !is_trusted(&peer) {
        return peer;
    }
    // Split as bytes: an entry that is no text (a byte a client wrote) is that entry alone, and
    // never hides the entries after it.
    let hops: Vec<&[u8]> = headers
        .get_all("x-forwarded-for")
        .iter()
        .flat_map(|value| value.as_bytes().split(|b| *b == b','))
        .collect();
    for hop in hops.into_iter().rev() {
        let hop = std::str::from_utf8(hop).unwrap_or_default().trim();
        // An address, or one with a port (`192.0.2.1:4711`, `[2001:db8::1]:4711`).
        let Some(ip) = hop
            .parse::<std::net::IpAddr>()
            .ok()
            .or_else(|| hop.parse::<SocketAddr>().ok().map(|a| a.ip()))
            .map(|ip| ip.to_canonical())
        else {
            return peer;
        };
        if !is_trusted(&ip) {
            return ip;
        }
    }
    peer
}
async fn public_budget(
    State(state): State<AppState>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let client = match request.extensions().get::<ClientAddr>() {
        Some(client) => client.0,
        None => {
            let Some(peer) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
                return ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "missing peer address".into(),
                )
                .into_response();
            };
            let client = client_address(peer.0.ip(), request.headers(), &state.trusted_proxies);
            request.extensions_mut().insert(ClientAddr(client));
            client
        }
    };
    let query = request.uri().query().unwrap_or_default();
    let SearchCost { cost, heavy } = match request.uri().path() {
        _ if request.method() == axum::http::Method::OPTIONS => SearchCost { cost: 1, heavy: 0 },
        "/v1/search" => search_cost(query, &state.config.api),
        "/v1/map/clusters" => map_cost(query, &state.config.api),
        _ => SearchCost { cost: 1, heavy: 0 },
    };
    let key = state::api_key(client);
    let minute = match state
        .budget(
            &[(key.clone(), state.config.api.requests_per_minute)],
            state.config.api.cache_capacity,
            "API rate limit exceeded",
            cost,
        )
        .await
    {
        Ok(minute) => minute,
        Err(error) => return error.into_response(),
    };
    let response = next.run(request).await;
    // A search answered 503 because it found no turn read nothing it is charged for by its
    // facets, trending window or relation: those units come back, so a client that asks again
    // after its `Retry-After`, as told, keeps its budget for card reads. Its reach and boost
    // units stay paid (their Nexus reads ran before the turn was looked for), and so does a
    // 503 after its reads began (a read past its time). A map count takes its turn before its
    // reach read: with none, its reach units come back too.
    let refund = heavy.min(cost - 1);
    if refund > 0 && response.extensions().get::<NotRun>().is_some() {
        state.refund(&key, minute, refund).await;
    }
    response
}

/// The budget units of a search with this query string. A reach search (`reach` or `boost`, each
/// a set read from Nexus), a related search, each facet asked (`facet=type,tags`: each counts
/// the whole matching set) and a trending page (each started week of its window: it counts
/// every reference inside it) cost their own units, a search with several all of them together;
/// any other search costs one. An unknown facet adds nothing and a window the search refuses
/// counts as one week: such a search answers 400.
pub(crate) fn search_cost(query: &str, api: &crate::config::ApiConfig) -> SearchCost {
    let (mut reach, mut boost, mut related, mut trending) = (false, false, false, false);
    let mut facets = std::collections::BTreeSet::new();
    let mut window = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match &*key {
            "reach" => reach = true,
            "boost" => boost = true,
            "related" => related = true,
            "sort" => trending = value == "trending",
            "window" => window = Some(value),
            "facet" => facets.extend(
                value
                    .split(',')
                    .filter(|f| matches!(*f, "type" | "tags" | "host" | "category"))
                    .map(str::to_owned),
            ),
            _ => {}
        }
    }
    let weeks = if trending {
        trend_window(window.as_deref()).map_or(1, |span| {
            usize::try_from((span.num_hours() + 7 * 24 - 1) / (7 * 24)).unwrap_or(1)
        })
    } else {
        0
    };
    let heavy = usize::from(related) * api.related_cost
        + facets.len() * api.facet_cost
        + weeks * api.trending_cost;
    let cost = (usize::from(reach) + usize::from(boost)) * api.reach_cost + heavy;
    SearchCost {
        cost: cost.max(1),
        heavy,
    }
}
/// The budget units of a map clusters count with this query string: `reach` reads a set from
/// Nexus as a search's does and costs as much (`limits.reach_cost`), any other count one. The
/// count takes its turn before that read, so those units come back when it finds none.
pub(crate) fn map_cost(query: &str, api: &crate::config::ApiConfig) -> SearchCost {
    if url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key == "reach") {
        SearchCost {
            cost: api.reach_cost,
            heavy: api.reach_cost,
        }
    } else {
        SearchCost { cost: 1, heavy: 0 }
    }
}
/// What a request costs ([`search_cost`], [`map_cost`]): all its units, and those of the part
/// that comes back when it finds no turn (a search's facets, trending window or relation; a map
/// count's reach).
pub(crate) struct SearchCost {
    pub(crate) cost: usize,
    pub(crate) heavy: usize,
}

/// Whether `origin` may call the public listener (`api.cors_allow_origins`).
fn cors_allowed(state: &AppState, origin: Option<&header::HeaderValue>) -> bool {
    let origins = &state.config.api.cors_allow_origins;
    origin.is_some_and(|origin| {
        origins.iter().any(|o| o == "*")
            || origin
                .to_str()
                .is_ok_and(|origin| origins.iter().any(|o| o == origin))
    })
}
/// CORS headers for browser clients on the public listener, outermost so that budget refusals
/// (429 with `Retry-After`) are readable cross-origin too. No credentials: the public API takes
/// no cookies or tokens. In `*` mode every response carries them; with an origin list only
/// allowed origins get them, and every response carries `Vary: Origin`.
async fn cors_headers(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let origin = request.headers().get(header::ORIGIN).cloned();
    let mut response = next.run(request).await;
    let origins = &state.config.api.cors_allow_origins;
    if origins.is_empty() {
        return response;
    }
    let any = origins.iter().any(|o| o == "*");
    // In `*` mode the headers do not depend on the request, so they go on every response: a
    // shared cache filled by a request without Origin (curl, a server) still serves browsers.
    let allowed = any || cors_allowed(&state, origin.as_ref());
    let headers = response.headers_mut();
    if !any {
        headers.append(header::VARY, header::HeaderValue::from_static("origin"));
    }
    if allowed {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            if any {
                header::HeaderValue::from_static("*")
            } else {
                origin.expect("allowed origin")
            },
        );
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            header::HeaderValue::from_static("retry-after, etag"),
        );
    }
    response
}
/// Answer CORS preflights inside the budget layer, so they share the per-IP budget. A refused
/// origin gets no CORS headers, which the browser treats as a refusal.
async fn cors_preflight(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let preflight = request.method() == axum::http::Method::OPTIONS
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    if !preflight || state.config.api.cors_allow_origins.is_empty() {
        return next.run(request).await;
    }
    if !cors_allowed(&state, request.headers().get(header::ORIGIN)) {
        return StatusCode::NO_CONTENT.into_response();
    }
    (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST"),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, "content-type"),
            (header::ACCESS_CONTROL_MAX_AGE, "600"),
        ],
    )
        .into_response()
}

/// Swagger UI for the public document, from the vendored bundle; no second spec route.
fn swagger_ui(config: &crate::config::ApiConfig) -> Router<AppState> {
    if !config.swagger_ui {
        return Router::new();
    }
    // No validator badge: off localhost Swagger UI would load validator.swagger.io as an image.
    Router::from(
        utoipa_swagger_ui::SwaggerUi::new("/swagger-ui")
            .config(utoipa_swagger_ui::Config::new(["/v1/openapi.json"]).validator_url("none")),
    )
}
/// The vendored bundle (Swagger UI 5.32.6) runs no inline script. Its standalone preset renders
/// the logo SVG with one fixed `<style>` element, allowed by its hash (a test recomputes it from
/// the served bundle), and its CSS embeds twelve data: images.
pub const SWAGGER_UI_CSP: &str = "default-src 'self'; style-src 'self' 'sha256-RL3ie0nH+Lzz2YNqQN83mnU0J1ot4QL7b99vMdIX99w='; img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'";
/// Outermost, so `/swagger-ui` redirects, assets, asset 404s and budget 429s all carry the
/// headers, and no other path does (a layer on the merged router would also wrap its fallback,
/// i.e. every unmatched public path).
async fn swagger_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    let swagger = path == "/swagger-ui" || path.starts_with("/swagger-ui/");
    let mut response = next.run(request).await;
    if swagger {
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            header::HeaderValue::from_static(SWAGGER_UI_CSP),
        );
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        );
    }
    response
}
pub fn router(state: AppState) -> Router {
    std::sync::LazyLock::force(&PUBLIC_DOCUMENT);
    let routes = rest_routes();
    let mut all = routes.clone().merge(crate::agents::routes());
    if state.config.api.mcp {
        // The tools answer through the REST routes, under the same layers. Their calls are not
        // counted as requests of their own (the MCP message that made them is), and they have
        // no deadline of their own: the tool call that makes them has one for all its calls
        // (`ApiConfig::tool_timeout`, counted from the MCP message's start).
        let rest = public_layers(routes, state.clone(), false);
        // A GET (and so a HEAD) is a browser's or a probe's (`agents::mcp_get`); every other
        // method is MCP's.
        let mcp = crate::agents::mcp::service(rest, state.clone());
        all = all.route(
            "/mcp",
            axum::routing::get(crate::agents::mcp_get).fallback_service(mcp),
        );
    }
    with_public_layers(all.merge(swagger_ui(&state.config.api)), state)
}
/// The public `/v1` routes.
fn rest_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/info", get(info))
        .route("/v1/changes/lookup", post(crate::change_api::lookup))
        .route("/v1/search", get(search))
        .route("/v1/map/clusters", get(map_clusters))
        .route("/v1/groups/{id}", get(group))
        .route("/v1/resources/lookup", post(lookup))
        .route("/v1/resources/by-uri", get(by_uri))
        .route("/v1/resources/{id}", get(resource))
        .route("/v1/resources/{id}/occurrences", get(occurrences::list))
        .route("/v1/resources/{id}/episodes", get(episodes::list))
        .route("/v1/resources/{id}/collections", get(collections::list))
        .route("/v1/occurrences/lookup", post(occurrences::lookup))
        .route("/v1/resolve", post(resolve))
        .route("/v1/suppressions/log", get(suppressions::public_log))
        .route("/v1/openapi.json", get(openapi))
        .route("/v1/dumps/osm_place.ndjson.gz", get(osm_dump))
}
/// The public listener's layer stack around `routes`: the panic backstop innermost, then the
/// request deadline, CORS preflights, the per-IP budget, CORS headers, the body limit, the
/// request count and, outermost, the path-scoped Swagger headers. Public so a test can mount a
/// route under exactly this stack.
pub fn with_public_layers(routes: Router<AppState>, state: AppState) -> Router {
    public_layers(routes, state, true)
}
/// `with_public_layers` for the listener itself (`outer`: counted, under the request deadline) or
/// for the calls an MCP tool makes through it (not counted, and under the tool call's deadline,
/// which `agents::mcp` keeps).
fn public_layers(routes: Router<AppState>, state: AppState, outer: bool) -> Router {
    let mut routes = panic_backstop(routes, &state, "public");
    if outer {
        routes = routes.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            request_deadline,
        ));
    }
    let mut router = routes
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            cors_preflight,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            public_budget,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            cors_headers,
        ))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024));
    if outer {
        router = router.layer(axum::middleware::from_fn_with_state(
            state.clone(),
            public_requests,
        ));
    }
    if state.config.api.swagger_ui {
        router = router.layer(axum::middleware::from_fn(swagger_headers));
    }
    router.with_state(state)
}
/// When a request's deadline started to run (`request_deadline`), as an extension of the
/// request.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RequestStarted(pub(crate) Instant);
/// A request that takes longer than `limits.request_timeout_secs` to answer is answered 504: a
/// slow statement or a pool that is exhausted holds a request no longer than that. The deadline
/// covers the handler up to its response's head; a body it streams (the dump) is not under it.
/// The request carries the instant it started ([`RequestStarted`]), for what must end inside
/// the deadline (an MCP tool call).
async fn request_deadline(
    State(state): State<AppState>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let deadline = Duration::from_secs(state.config.api.request_timeout_secs);
    request
        .extensions_mut()
        .insert(RequestStarted(Instant::now()));
    match tokio::time::timeout(deadline, next.run(request)).await {
        Ok(response) => response,
        Err(_) => ApiError(
            StatusCode::GATEWAY_TIMEOUT,
            "the request took too long".into(),
        )
        .into_response(),
    }
}
/// Counts and times every request on a listener (`pinakes_api_requests_total`,
/// `pinakes_api_request_duration_seconds`) by the route's path template, never the path asked
/// (`unmatched` when no route has it), and by the status answered. Outermost but for the Swagger
/// headers, so a 429 of the budget and a 504 of the deadline are counted too.
async fn count_request(
    state: AppState,
    listener: &'static str,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or("unmatched", |path| path.as_str())
        .to_owned();
    let started = Instant::now();
    let response = next.run(request).await;
    let metrics = &state.metrics;
    metrics
        .api_requests
        .with_label_values(&[listener, &route, response.status().as_str()])
        .inc();
    metrics
        .api_duration
        .with_label_values(&[listener, &route])
        .observe(started.elapsed().as_secs_f64());
    response
}
async fn public_requests(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    count_request(state, "public", request, next).await
}
async fn admin_requests(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    count_request(state, "admin", request, next).await
}
/// Marks a plain-text answer a handler wrote itself, which quotes no input: the rejection layer
/// leaves it as it is.
#[derive(Clone, Copy)]
pub(crate) struct OwnText;
/// Marks a response the panic backstop produced, so the layer around it can log the path.
#[derive(Clone, Copy)]
struct CaughtPanic;
/// An extractor's rejection (a query, path or body axum could not read) answers in plain text
/// with the input it could not read: an unknown parameter's name, a value of the wrong type, a
/// bare string where an object was expected. Any of them may be a link. The answer keeps its
/// status and says what the route takes (`rejection_message`), never the input.
async fn rejection_without_input(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    if response.extensions().get::<OwnText>().is_some() {
        return response;
    }
    let plain = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/plain"));
    if !response.status().is_client_error() || !plain {
        return response;
    }
    let status = response.status();
    let message = rejection_message(&method, &path, status);
    (status, Json(json!({ "error": message }))).into_response()
}
/// What a route takes, for a request axum could not read.
fn rejection_message(method: &axum::http::Method, path: &str, status: StatusCode) -> &'static str {
    match status {
        StatusCode::PAYLOAD_TOO_LARGE => return "the body is over 2 MB",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => {
            return "the body must be JSON (content-type: application/json)"
        }
        _ => {}
    }
    if method == axum::http::Method::GET {
        return "the path or a query parameter could not be read; /v1/openapi.json lists what this route takes";
    }
    match path {
        "/mcp" => "an MCP message is one JSON-RPC body (content-type: application/json) from a client that accepts application/json and text/event-stream",
        "/v1/resolve" => "the body must be a JSON object with a `uri` string",
        "/v1/resources/lookup" => {
            "the body must be a JSON object with `ids` or `uris`, arrays of strings"
        }
        "/v1/changes/lookup" | "/v1/occurrences/lookup" => {
            "the body must be a JSON object with `resource_ids` or `uris`, arrays of strings"
        }
        "/v1/suppressions" => "the body must be a JSON object with a `uri` or an `id`, and a `reason` (illegal, child_safety, copyright, personal_data, abuse, malware, spam or other)",
        p if p.starts_with("/v1/groups/") => {
            "the body must be a JSON object with a `members` array"
        }
        _ => "the body must be JSON as /v1/openapi.json describes",
    }
}
/// Backstop: a handler panic answers 500 (counted in `pinakes_api_panics_total`) instead of
/// dropping the connection, and the request path is logged (never the payload). Innermost, so
/// the listener's other layers (CORS, Swagger headers) still shape the response. Around it, an
/// extractor's rejection is answered without the input it quotes (`rejection_without_input`).
fn panic_backstop(
    routes: Router<AppState>,
    state: &AppState,
    listener: &'static str,
) -> Router<AppState> {
    let panics = state.metrics.api_panics.clone();
    routes
        .layer(tower_http::catch_panic::CatchPanicLayer::custom(
            move |_: Box<dyn std::any::Any + Send>| {
                panics.inc();
                let mut response = ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error".into(),
                )
                .into_response();
                response.extensions_mut().insert(CaughtPanic);
                response
            },
        ))
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| async move {
                let path = request.uri().path().to_owned();
                let response = next.run(request).await;
                if response.extensions().get::<CaughtPanic>().is_some() {
                    tracing::error!(listener, path = %path, "API handler panicked; answered 500");
                }
                response
            },
        ))
        .layer(axum::middleware::from_fn(rejection_without_input))
}
// Here and not beside `ApiError`: the line it logs is this module's (`pinakes_core::api`).
impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(error: E) -> Self {
        let error: anyhow::Error = error.into();
        tracing::error!(error=%crate::resolver::log_error(&error),"request failed");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal server error".into(),
        )
    }
}
#[derive(Clone, Debug, Default, Deserialize, Serialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct SearchQuery {
    pub q: Option<String>,
    /// One schema.org type, or up to 10 comma-separated: any of them (OR), each with its
    /// subtypes (`Event` matches `MusicEvent`).
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    /// Cards of any type but these: one schema.org type, or up to 50 comma-separated, each with
    /// its subtypes (`Event` leaves `MusicEvent` out too). A link with no type yet (not read, or
    /// unreachable) is left out, as the `type` facet does not count it. Combines with `type`:
    /// `type=CreativeWork&exclude_type=Article`.
    pub exclude_type: Option<String>,
    pub category: Option<String>,
    /// One host, or up to 10 comma-separated: links on any of them (OR), each exactly as the
    /// links' URLs name it (`www.youtube.com` and `youtube.com` are two hosts); spaces around a
    /// host are ignored.
    pub host: Option<String>,
    /// Links carrying one exact identifier, on any service and in any spelling:
    /// `mbid:{uuid}` (a MusicBrainz recording, release, release group or artist, the MBID a
    /// MusicBrainz page was merged from, or a music video's own MBID when it is keyed by its song),
    /// `wikidata:{Q-id}`, `isrc:{code}`, `upc:{barcode}`, `isbn:{ISBN-10 or ISBN-13}`,
    /// `imdb:{tt…}` (an IMDb title), `podcast:{GUID}` (a podcast's `podcast:guid`),
    /// `osm:{type}/{id}`, `doi:{DOI}`, `gtin:{barcode}` (a product, in any of its lengths), any
    /// key exactly as a resource read lists it in `keys`, or another namespace a source records
    /// (its page in docs/sources names it).
    pub key: Option<String>,
    /// Resource ID: what the people who tagged it also referenced, ranked by how many of them
    /// did, then by the newest of those references (not with `sort`). A resource in a group
    /// stands for the group, whose members are never listed.
    pub related: Option<String>,
    pub tags: Option<String>,
    #[serde(rename = "match")]
    pub match_mode: Option<String>,
    pub author: Option<String>,
    /// `following`, `friends` or `wot_2` of `viewer`: only references by authors in that set
    /// count (a filter). `wot_2` needs a Nexus that serves the reach-set route (else 501).
    pub reach: Option<String>,
    /// `following`, `friends` or `wot_2` of `viewer`: cards that authors in that set referenced
    /// rank higher, the more of them and the more recently they did, and nothing is left out
    /// (with the default ranking, `sort=relevance` or `sort=trending`).
    pub boost: Option<String>,
    pub viewer: Option<String>,
    /// `relevance` (how well `q` matches: the name, then tag labels, then the description;
    /// the activity score breaks ties; needs `q`), `activity`, `recent`, `distance` (needs
    /// `near`), `start` or `trending`. Default: `relevance` when `q` is set (not with `related`),
    /// else `activity`.
    pub sort: Option<String>,
    /// With `sort=trending` or `related`: how far back references count, `1h`–`90d` (`{n}h` or
    /// `{n}d`), default `7d` for trending and `limits.related_window_days` for related.
    pub window: Option<String>,
    #[param(minimum = 1, maximum = 500)]
    pub limit: Option<usize>,
    /// Authenticated opaque keyset cursor from this daemon; invalid after restart. Restart pagination on HTTP 400.
    pub cursor: Option<String>,
    /// Counts over the whole filtered set, comma-separated, any of: `type` (card types), `tags`
    /// (labels), `host` (services, as `host` takes them), `category` (categories such as
    /// OpenStreetMap's `amenity/cafe`, as `category` takes them); `collapse` changes the rows,
    /// not the counts.
    pub facet: Option<String>,
    /// West,south,east,north in degrees; west > east crosses the antimeridian.
    pub bbox: Option<String>,
    /// Latitude,longitude in degrees; requires radius and excludes bbox.
    pub near: Option<String>,
    /// Positive metres, at most the configured maximum (200000 by default).
    pub radius: Option<String>,
    /// Inclusive start time lower bound: RFC3339, Unix milliseconds, or relative to the request
    /// (`now`, `now+7d`, `now-12h`; the current minute).
    pub from: Option<String>,
    /// Inclusive start time upper bound: RFC3339, Unix milliseconds, or relative (`now+30d`).
    pub to: Option<String>,
    /// Resource ID of the accepted event venue; filters event units.
    pub venue: Option<String>,
    /// A collection post's URI (an item's `uri` from `GET /v1/resources/{id}/collections`): the
    /// cards whose link, or an alias's, it holds.
    pub in_collection: Option<String>,
    /// `true`: job postings that may be done remotely; `false`: job postings that may not.
    pub remote: Option<bool>,
    /// `true`: job postings past their `validThrough` (closed) are listed too; they are left out
    /// otherwise.
    pub closed: Option<bool>,
    /// Recipes with these ingredients: up to three, comma-separated, each of letters, digits,
    /// spaces and hyphens. Each must match a whole word (or words) of an ingredient's name as the
    /// recipe's card records it, without amounts (`flour` matches "all-purpose flour").
    pub ingredient: Option<String>,
    /// A list view with one row per group: the matching member with the most references, as its
    /// own card; links in no group stay rows of their own.
    #[param(value_type = Option<CollapseMode>)]
    pub collapse: Option<String>,
    /// `true`: only things someone referenced on Pubky: no catalogue card nobody referenced.
    pub referenced: Option<bool>,
}
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CollapseMode {
    Group,
}
#[derive(Deserialize, Serialize)]
struct PageCursor {
    score: f64,
    id: String,
    at: DateTime<Utc>,
    filter: String,
}
impl PageCursor {
    fn encode(&self, template: &SimpleHmac<blake3::Hasher>) -> anyhow::Result<String> {
        Ok(seal(&serde_json::to_vec(self)?, template))
    }
    fn decode(s: &str, template: &SimpleHmac<blake3::Hasher>) -> Result<Self, ApiError> {
        open(s, 2048, template)
            .and_then(|payload| serde_json::from_slice(&payload).ok())
            .ok_or_else(|| ApiError::bad("invalid cursor"))
    }
}
#[derive(Serialize, ToSchema)]
pub struct TagFacet {
    pub label: String,
    pub count: i64,
}
#[derive(Serialize, ToSchema)]
pub struct TypeFacet {
    #[serde(rename = "type")]
    pub type_name: String,
    /// Where the type sits in schema.org, from `Thing` down to the type itself
    /// (`["Thing", "CreativeWork", "MusicRecording"]`): enough to build the tree and roll
    /// counts up into families.
    pub type_path: Vec<String>,
    pub count: i64,
}
#[derive(Serialize, ToSchema)]
pub struct HostFacet {
    /// The host as `host` takes it: exactly as the links' URLs name it (`www.youtube.com` and
    /// `youtube.com` are two hosts).
    pub host: String,
    /// The service's name as its cards show it in `site` (`YouTube`, `Wikipedia (en)`, `X`): the
    /// service its links are on, else the source that reads them, else the site name their pages
    /// give most often, else the host without `www.`. One per host. Plain text.
    pub site: String,
    pub count: i64,
}
#[derive(Serialize, ToSchema)]
pub struct CategoryFacet {
    /// A category as `category` takes it: a place's OpenStreetMap `key/value` (`amenity/cafe`),
    /// or the `category` a page's schema.org data gives.
    pub category: String,
    pub count: i64,
}
/// The facets `facet` asked for, over the whole filtered set.
#[derive(Serialize, ToSchema)]
pub struct Facets {
    /// `facet=tags`: the labels the filtered links carry, most frequent first, at most 100.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<TagFacet>>,
    /// `facet=type`: the card types of the filtered set, most frequent first.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub types: Option<Vec<TypeFacet>>,
    /// `facet=host`: the services of the filtered set, most frequent first, at most 100.
    /// A host `pubky://` objects use (a user's key) is not a service and is left out.
    #[serde(rename = "host", skip_serializing_if = "Option::is_none")]
    pub hosts: Option<Vec<HostFacet>>,
    /// `facet=category`: the categories of the filtered set (a place's OpenStreetMap
    /// `key/value`, a page's schema.org `category`), most frequent first, at most 100.
    #[serde(rename = "category", skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<CategoryFacet>>,
}
/// The most entries `facet=tags`, `facet=host` and `facet=category` list each.
pub const FACET_LIST_CAP: i64 = 100;
/// The links per host `facet=host` tries for the service's name (`HostFacet::site`).
const FACET_SITE_SAMPLE: i32 = 8;
/// The facets a search asked for.
#[derive(Clone, Copy, Default)]
struct FacetsAsked {
    tags: bool,
    types: bool,
    hosts: bool,
    categories: bool,
}
impl FacetsAsked {
    fn any(self) -> bool {
        self.tags || self.types || self.hosts || self.categories
    }
}
/// The facets of a search: any of `type`, `tags`, `host` and `category`, comma-separated.
fn facets_asked(facet: Option<&str>) -> Result<FacetsAsked, ApiError> {
    let mut asked = FacetsAsked::default();
    let Some(facet) = facet else {
        return Ok(asked);
    };
    for name in facet.split(',') {
        match name {
            "tags" => asked.tags = true,
            "type" => asked.types = true,
            "host" => asked.hosts = true,
            "category" => asked.categories = true,
            _ => {
                return Err(ApiError::bad(
                    "facet must be one or more of type, tags, host and category, comma-separated",
                ))
            }
        }
    }
    Ok(asked)
}
#[derive(Serialize, ToSchema)]
pub struct SearchResponse {
    pub items: Vec<Card>,
    pub cursor: Option<String>,
    /// The `reach` or `boost` set was capped at 1,000 authors.
    pub reach_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facets: Option<Facets>,
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LookupRequest {
    #[serde(alias = "resource_ids")]
    pub ids: Option<Vec<String>>,
    pub uris: Option<Vec<String>>,
}
/// The resource IDs a lookup names: `ids` as given, then each of `uris` as its ID (normalised);
/// 1–500 together. An alias ID reads its root where
/// the lookup reads, and an unknown ID adds nothing.
pub(crate) fn lookup_ids(
    ids: Option<Vec<String>>,
    uris: Option<Vec<String>>,
) -> Result<Vec<String>, ApiError> {
    let (ids, uris) = (ids.unwrap_or_default(), uris.unwrap_or_default());
    if !(1..=500).contains(&(ids.len() + uris.len())) {
        return Err(ApiError::bad(
            "resource_ids and uris take 1–500 entries together",
        ));
    }
    if ids.iter().any(|s| !model::valid_id(s)) {
        return Err(ApiError::bad("invalid resource ID"));
    }
    let mut all = ids;
    for uri in &uris {
        all.push(
            model::identity(uri)
                .map_err(|e| ApiError::bad(e.to_string()))?
                .0,
        );
    }
    Ok(all)
}
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveRequest {
    pub uri: String,
}

/// The web page that opens a card whose own link is not one (`btc:block/…`, `uniprot:P69905`,
/// `fr:2026-07257`): the `page_url` its source read it from, as a client named by the source's
/// site ("mempool.space"), so a client links the card without building a URL. None for a web
/// link (it opens itself), a Pubky object (its app's clients open it, `resolver::pubky_apps`),
/// a page that is not `https:` or names a user or a credential, and one within a character of a
/// stored attribute's cap ([`model::ATTRIBUTE_VALUE_CAP`]; `model::truncate` cuts on a character
/// boundary, up to 3 bytes short of it): it may have been cut, and would link a page that is not
/// there.
fn page_client(uri: &str, doc: &ResourceMeta) -> Option<model::OpenIn> {
    let scheme = uri.split_once(':')?.0.to_ascii_lowercase();
    if matches!(scheme.as_str(), "http" | "https" | "pubky") {
        return None;
    }
    let page = doc.attributes.get("page_url")?;
    let url = url::Url::parse(page).ok()?;
    if url.scheme() != "https"
        || page.len() + 3 >= model::ATTRIBUTE_VALUE_CAP
        || !url.username().is_empty()
        || url.password().is_some()
        || crate::capability::is_capability_url(&url)
    {
        return None;
    }
    let fits = |s: &String| s.len() <= 64;
    let client = present(Some(&doc.site))
        .filter(fits)
        .or_else(|| url.host_str().map(str::to_owned).filter(fits))?;
    Some(model::OpenIn {
        client,
        url: page.clone(),
    })
}
/// A card from a row of `search_unit` (or a row shaped like one).
pub(crate) fn card(row: &Value) -> Result<Card, ApiError> {
    let doc: Option<ResourceMeta> = if row["doc"].get("type").is_some() {
        Some(serde_json::from_value(row["doc"].clone())?)
    } else {
        None
    };
    let id = row["id"].as_str().unwrap_or_default().to_owned();
    let occurrence = row
        .get("occurrence")
        .filter(|v| !v.is_null())
        .map(|o| OccurrenceKey {
            feed_id: id.clone(),
            feed_uri: row["uri"].as_str().unwrap_or_default().into(),
            uid: o["uid"].as_str().unwrap_or_default().into(),
            recurrence_id: present(o["recurrence_id"].as_str()),
            status: o["status"].as_str().unwrap_or("scheduled").into(),
        });
    let uri = row["uri"].as_str().unwrap_or_default().to_owned();
    // An occurrence is the feed's row with its own document: its URL, when it has one.
    let uri = match (&occurrence, &doc) {
        (Some(_), Some(d)) => present(Some(&d.url)).unwrap_or(uri),
        _ => uri,
    };
    let also_on = also_on_entries(&row["also_on"], Some(&uri));
    let status: String = row["status"].as_str().unwrap_or("pending").into();
    let type_path: Vec<String> =
        serde_json::from_value(row["type_path"].clone()).unwrap_or_default();
    // A link gone upstream shows nothing of its own.
    let embed = if status == "missing" {
        None
    } else {
        card_embed(
            &uri,
            doc.as_ref().map(EmbedDoc::from).as_ref(),
            row["osm_id"].as_i64().is_some(),
        )
        .map(|e| e.settled(&type_path))
    };
    // A read object's clients are its own, and an object not read yet has its kind's.
    let open_in = match &doc {
        Some(d) if d.open_in.is_empty() && status != "missing" => {
            page_client(&uri, d).into_iter().collect()
        }
        Some(d) => d.open_in.clone(),
        None => crate::resolver::pubky_apps::open_in(&uri),
    };
    let description = doc.as_ref().and_then(|d| present(d.description.as_deref()));
    let image = doc.as_ref().and_then(|d| present(d.image.as_deref()));
    // A credit goes with its field's value, never without it. A card shows no facts: their
    // credits are a read's (`detail`).
    let mut enriched: Vec<model::Credit> = doc
        .as_ref()
        .map(|d| {
            d.credits
                .iter()
                .filter(|c| match c.field {
                    model::CreditField::Image => image.is_some(),
                    model::CreditField::Description => description.is_some(),
                    _ => false,
                })
                .take(model::CREDITS_CAP)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    enriched.extend(doc.as_ref().and_then(labels_credit));
    // A post read, never one found gone or refused (a blocked card has none of the post).
    let post = doc
        .as_ref()
        .filter(|d| {
            status != "missing"
                && d.status != model::Status::Missing
                && d.attributes.get("blocked").is_none_or(|b| b != "true")
        })
        .and_then(|d| d.post.clone());
    Ok(Card {
        site: site(
            &uri,
            doc.as_ref().map(|d| d.site.as_str()),
            row["host"].as_str(),
        ),
        id,
        uri,
        status,
        type_name: present(row["type"].as_str()),
        type_path,
        name: present(row["name"].as_str())
            .or_else(|| doc.as_ref().and_then(|d| present(d.name.as_deref()))),
        description,
        image,
        stream: doc.as_ref().and_then(|d| d.stream.clone()),
        post,
        embed,
        episodes: None,
        point: doc.as_ref().and_then(|d| d.location.clone()),
        start: doc.as_ref().and_then(|d| d.start),
        end: doc.as_ref().and_then(|d| d.end),
        group: row
            .get("group")
            .and_then(|g| g["id"].as_str().map(|id| (id, g)))
            .map(|(id, g)| GroupRef {
                id: id.into(),
                size: g["size"].as_i64().unwrap_or(1),
            }),
        also_on,
        refs: vec![],
        collections: 0,
        open_in,
        attribution: credits(
            row["osm_id"]
                .as_i64()
                .map(|_| crate::resolver::osm::ATTRIBUTION.to_owned())
                .or_else(|| doc.as_ref().and_then(|d| d.attribution.clone())),
            // A zone derived from coordinates comes from ODbL boundary data: its own credit.
            doc.as_ref()
                .and_then(|d| d.event.timezone_attribution.clone()),
        ),
        credits: enriched,
        occurrence,
        maybe_same: same_events(row).map(|all| all.into_iter().take(3).collect()),
        because: because(row),
        labels: doc
            .as_ref()
            .filter(|d| d.catalogue.is_some())
            .map(|d| d.labels.clone()),
        catalogue: doc
            .as_ref()
            .and_then(|d| d.catalogue.as_ref())
            .map(|c| c.catalogue.clone()),
    })
}
/// The credit of a MusicBrainz catalogue card's labels (its genres there), on a card built
/// from one or a search's catalogue row: MusicBrainz's, from the entity's page.
fn labels_credit(doc: &ResourceMeta) -> Option<model::Credit> {
    let catalogue = doc.catalogue.as_ref()?;
    (catalogue.catalogue == "musicbrainz" && !doc.labels.is_empty())
        .then(|| {
            model::Credit::musicbrainz(
                model::CreditField::Labels,
                &format!("https://musicbrainz.org/{}", catalogue.source_id),
            )
        })
        .and_then(model::Credit::bounded)
}
/// Cards built from a catalogue that is off now show nothing of it (no `labels`): the start's
/// sweep gives their links back to fetching in the background, and until then they read as
/// cards of their link. A card without labels has no credit of them.
fn shown<'a>(cards: impl IntoIterator<Item = &'a mut Card>, config: &Config) {
    let on = crate::catalogue::join::joinable(&config.catalogues);
    for card in cards {
        if card.catalogue.as_deref().is_some_and(|c| !on.contains(&c)) {
            card.labels = None;
        }
        if card.labels.as_ref().is_none_or(Vec::is_empty) {
            card.credits
                .retain(|c| c.field != model::CreditField::Labels);
        }
    }
}
/// [`shown`] for a read, whose `from` names the catalogue too.
fn shown_detail(detail: &mut ResourceDetail, config: &Config) {
    if let Some(catalogue) = detail.card.catalogue.clone() {
        shown(std::iter::once(&mut detail.card), config);
        if detail.card.labels.is_none()
            && detail.details.from.as_deref() == Some(catalogue.as_str())
        {
            detail.details.from = None;
        }
    }
}
/// A card's `embed` (docs/api.md, Embed): the player its link names (`embed::link`), else a
/// Mastodon post's own frame, else an OpenStreetMap card's map (`osm`: the row is an OSM
/// object), else the frame its document stores (its oEmbed answer's or its page's own).
fn card_embed(uri: &str, doc: Option<&EmbedDoc>, osm: bool) -> Option<crate::embed::Embed> {
    // A link found gone, a post among them while a later read fails (`changes::gone_social`: its
    // document stays `missing`), shows nothing of its own.
    if doc.is_some_and(|d| d.status == Some(model::Status::Missing)) {
        return None;
    }
    if let Some(embed) = crate::embed::link(uri) {
        return Some(embed);
    }
    let doc = doc?;
    // A post that Mastodon's own API answered for: another fediverse server may have no `/embed`.
    if doc.source.as_deref() == Some("mastodon")
        && doc.type_name.as_deref() == Some("SocialMediaPosting")
    {
        if let Some(embed) = crate::embed::mastodon(uri) {
            return Some(embed);
        }
    }
    if osm {
        if let Some(embed) = doc
            .location
            .as_ref()
            .and_then(|p| crate::embed::map(p, doc.bbox))
        {
            return Some(embed);
        }
    }
    doc.embed.clone()
}
/// What `card_embed` reads of a stored document: a card's whole one, only these keys of a tagged
/// `also_on` member's (`member_embeds`, `EMBED_DOC`).
#[derive(Default, Deserialize)]
struct EmbedDoc {
    #[serde(default)]
    status: Option<model::Status>,
    #[serde(default)]
    source: Option<String>,
    #[serde(rename = "type", default)]
    type_name: Option<String>,
    #[serde(default)]
    location: Option<model::Point>,
    #[serde(default)]
    bbox: Option<[f64; 4]>,
    #[serde(default)]
    embed: Option<crate::embed::Embed>,
}
impl From<&ResourceMeta> for EmbedDoc {
    fn from(d: &ResourceMeta) -> Self {
        Self {
            status: Some(d.status.clone()),
            source: Some(d.source.clone()),
            type_name: Some(d.type_name.clone()),
            location: d.location.clone(),
            bbox: d.bbox,
            embed: d.embed.clone(),
        }
    }
}
/// The keys of a document `EmbedDoc` reads, as SQL over `resource_document` (an OSM object's
/// document is its `osm_place` version's there).
const EMBED_DOC: &str =
    "jsonb_strip_nulls(jsonb_build_object('status',doc->'status','source',doc->'source',\
'type',doc->'type','location',doc->'location','bbox',doc->'bbox','embed',doc->'embed'))";
/// A related row's `because`, when the row has one.
fn because(row: &Value) -> Option<Because> {
    let b = row.get("because").filter(|v| v.is_object())?;
    Some(Because {
        shared: b["shared"].as_i64().unwrap_or(0),
        taggers: b["taggers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .take(BECAUSE_TAGGERS)
                    .collect()
            })
            .unwrap_or_default(),
    })
}
/// The most links one card names as `refs`.
const REFS: usize = 5;
/// The most references counted for one link when ranking `refs`: a link past it ranks with the
/// others past it, by URI, and a read never scans a link's every reference.
const REFS_COUNTED: i64 = 1000;
/// The most aliases of one card whose references are counted for `refs`: those most recently
/// referenced, each found by its newest reference alone. A card with many referenced spellings
/// costs a read at most this many counts besides its own link's.
const REFS_ALIASES: i64 = 31;
/// Fills each card's `refs`: the referenced links among its own and its aliases' (the
/// [`REFS_ALIASES`] most recently referenced), most referenced first (counted up to
/// [`REFS_COUNTED`], then by URI), at most [`REFS`]. A gone social post's are its own link's
/// alone: a spelling's link can carry the post's title. The same selection fills exact,
/// non-derived `also_on` members, omitting empty or canonical-only lists. One reference query
/// for all distinct card and member IDs of a response, and one for the missing rows among them.
/// Then the stored `embed` of tagged `also_on`
/// members (`member_embeds`) and each card's `collections` (`collections::count`), one query
/// more each, and a show's `episodes` (`episodes::on_cards`), only when the response holds a show.
pub(crate) async fn with_refs<'a>(
    pool: &PgPool,
    cards: impl IntoIterator<Item = &'a mut Card>,
) -> Result<(), ApiError> {
    let mut cards: Vec<&mut Card> = cards.into_iter().collect();
    // Share the bounded reference selection and privacy check with exact group members.
    // Deduplicate across the whole response: no query per card or also-on entry.
    let mut ids: Vec<String> = cards.iter().map(|c| c.id.clone()).collect();
    ids.extend(
        cards
            .iter()
            .flat_map(|c| &c.also_on)
            .filter(|e| !e.derived && e.kind.as_deref() != Some("maybe"))
            .filter_map(|e| e.id.clone()),
    );
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Ok(());
    }
    let missing: Vec<(String, Value)> =
        sqlx::query_as("SELECT id,doc FROM resource WHERE id=ANY($1) AND doc->>'status'='missing'")
            .bind(&ids)
            .fetch_all(pool)
            .await?;
    // A card whose document is `missing` (a link found gone, while a later read failed) takes no
    // frame from its referenced links either: they are its own link's spellings.
    let doc_missing: std::collections::BTreeSet<String> =
        missing.iter().map(|(id, _)| id.clone()).collect();
    let gone: Vec<String> = missing
        .into_iter()
        .filter(|(_, doc)| {
            serde_json::from_value::<ResourceMeta>(doc.clone())
                .is_ok_and(|doc| crate::changes::gone_social(&doc))
        })
        .map(|(id, _)| id)
        .collect();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "WITH cards AS (SELECT DISTINCT id AS card FROM unnest($1::text[]) id), \
         links AS (SELECT card, card AS id FROM cards \
         UNION ALL SELECT c.card, s.alias_id FROM cards c CROSS JOIN LATERAL \
           (SELECT a.alias_id FROM resource_alias a CROSS JOIN LATERAL \
             (SELECT max(f.created_at) AS newest FROM reference f WHERE f.resource_id = a.alias_id) r \
            WHERE a.root_id = c.card AND c.card <> ALL($5) AND r.newest IS NOT NULL ORDER BY r.newest DESC, a.alias_id LIMIT $4) s), \
         counted AS (SELECT l.card, x.uri, c.n FROM links l JOIN resource x ON x.id = l.id \
           CROSS JOIN LATERAL (SELECT count(*) AS n FROM \
             (SELECT 1 FROM reference f WHERE f.resource_id = l.id LIMIT $3) f) c WHERE c.n > 0) \
         SELECT card, uri FROM (SELECT card, uri, row_number() OVER (PARTITION BY card ORDER BY n DESC, uri) AS k FROM counted) s \
         WHERE k <= $2 ORDER BY card, k",
    )
    .bind(&ids)
    .bind(REFS as i64)
    .bind(REFS_COUNTED)
    .bind(REFS_ALIASES)
    .bind(&gone)
    .fetch_all(pool)
    .await?;
    let mut by_card: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (card, uri) in rows {
        by_card.entry(card).or_default().push(uri);
    }
    for card in cards.iter_mut() {
        if let Some(refs) = by_card.get(&card.id) {
            card.refs.clone_from(refs);
        }
        for entry in &mut card.also_on {
            if entry.derived || entry.kind.as_deref() == Some("maybe") {
                continue;
            }
            if let Some(refs) = entry.id.as_ref().and_then(|id| by_card.get(id)) {
                if refs.len() != 1 || refs[0] != entry.uri {
                    entry.refs.clone_from(refs);
                }
            }
        }
    }
    // A card whose canonical link names no player may be read through another link that does
    // (an `http:` spelling's card, a short link): its first referenced link that names one.
    for card in cards.iter_mut() {
        if card.embed.is_none() && card.status != "missing" && !doc_missing.contains(&card.id) {
            card.embed = card
                .refs
                .iter()
                .find_map(|r| crate::embed::link(r))
                .map(|e| e.settled(&card.type_path));
        }
    }
    music_identity::images(pool, &mut cards).await?;
    member_embeds(pool, &mut cards).await?;
    collections::count(pool, cards.iter_mut().map(|c| &mut **c)).await?;
    episodes::on_cards(pool, cards.iter_mut().map(|c| &mut **c)).await?;
    crate::suppression::strip(pool, cards).await
}
/// A tagged member as `member_embeds` reads it: ID, URI, whether it is `missing`, the keys
/// `EmbedDoc` reads (only when its link names no frame), its type path, whether it is an OSM row.
type MemberRow = (String, String, bool, Option<Value>, Vec<String>, bool);
/// Fills the `embed` of each tagged `also_on` member whose link names none (`embed::link`) as its
/// own card shows it (`card_embed`: a Mastodon post's or a map's frame, else the one it stores;
/// docs/api.md, Embed); a `missing` member has none, not even its link's. One query over the
/// tagged members, reading only the keys `card_embed` needs (`EMBED_DOC`) of those whose link
/// names none, and none when no card has a tagged member.
async fn member_embeds(pool: &PgPool, cards: &mut [&mut Card]) -> Result<(), ApiError> {
    let tagged: Vec<String> = cards
        .iter()
        .flat_map(|c| c.also_on.iter())
        .filter_map(|e| e.id.clone())
        .collect();
    if tagged.is_empty() {
        return Ok(());
    }
    let unframed: Vec<String> = cards
        .iter()
        .flat_map(|c| c.also_on.iter())
        .filter(|e| e.embed.is_none())
        .filter_map(|e| e.id.clone())
        .collect();
    // Every tagged member's status (a gone one shows no frame, not even its link's), and the
    // keys `card_embed` reads of those whose link names none.
    let rows: Vec<MemberRow> = sqlx::query_as(&format!(
        "SELECT id, uri, coalesce(status = 'missing' OR doc->>'status' = 'missing', false), \
             CASE WHEN id = ANY($2) THEN {EMBED_DOC} END, coalesce(type_path, '{{}}'), \
             osm_id IS NOT NULL FROM resource_document WHERE id = ANY($1)"
    ))
    .bind(&tagged)
    .bind(&unframed)
    .fetch_all(pool)
    .await?;
    let mut gone = std::collections::BTreeSet::new();
    let mut stored: BTreeMap<String, crate::embed::Embed> = BTreeMap::new();
    for (id, uri, missing, doc, type_path, osm) in rows {
        if missing {
            gone.insert(id);
            continue;
        }
        let Some(doc) = doc.and_then(|d| serde_json::from_value::<EmbedDoc>(d).ok()) else {
            continue;
        };
        if let Some(embed) = card_embed(&uri, Some(&doc), osm)
            .and_then(|e| e.bounded())
            .map(|e| e.settled(&type_path))
        {
            stored.insert(id, embed);
        }
    }
    for entry in cards.iter_mut().flat_map(|c| c.also_on.iter_mut()) {
        let Some(id) = entry.id.as_ref() else {
            continue;
        };
        if gone.contains(id) {
            entry.embed = None;
        } else if entry.embed.is_none() {
            entry.embed = stored.get(id).cloned();
        }
    }
    Ok(())
}
/// A card's `maybe_same` as SQL, over a unit's ID and type path and the two hints' switches (SQL
/// expressions): with `events`, the same-event hint for an event and, for an app's store card, up
/// to `n` other store cards with its `app_match` fact (the same website host and name), each with
/// score 1, by URI; with `recordings`, the same-recording hint for a recording
/// ([`same_recording_sql`]); else `NULL`. An alias, a missing card, a suppressed card, a link somebody
/// only previewed (`only_previewed`) and a member of the card's own group are never named.
pub(crate) fn maybe_same_sql(
    unit: &str,
    type_path: &str,
    n: u32,
    events: &str,
    recordings: &str,
) -> String {
    let recordings = same_recording_sql(unit, type_path, n, recordings);
    format!(
        "coalesce(maybe_same_hint({unit},{type_path},{n},{events},false),{recordings},CASE WHEN {events} THEN (SELECT jsonb_agg(jsonb_build_object('id',same_app.id,'uri',same_app.uri,'host',same_app.host,'site',same_app.site,'start',NULL,'score',1) ORDER BY same_app.uri) \
         FROM (SELECT DISTINCT same_r.id,same_r.uri,same_r.host,same_r.doc->>'site' AS site FROM resource_fact same_f \
         JOIN resource_fact same_g ON same_g.name='app_match' AND same_g.value=same_f.value AND same_g.resource_id<>same_f.resource_id AND same_g.expires_at>now() AND same_g.source NOT IN (SELECT source FROM also_on_source_off) \
         JOIN resource same_r ON same_r.id=same_g.resource_id \
         WHERE same_f.resource_id={unit} AND same_f.name='app_match' AND same_f.expires_at>now() AND same_f.source NOT IN (SELECT source FROM also_on_source_off) AND same_r.status<>'missing' AND NOT same_r.suppressed \
         AND NOT EXISTS (SELECT 1 FROM resource_alias same_alias WHERE same_alias.alias_id=same_r.id) AND NOT only_previewed(same_r.id) \
         AND NOT EXISTS (SELECT 1 FROM group_unit same_a JOIN group_unit same_b ON same_b.group_id=same_a.group_id WHERE same_a.unit_id={unit} AND same_b.unit_id=same_r.id AND same_a.group_id IS NOT NULL) \
         ORDER BY same_r.uri LIMIT {n}) same_app) END)"
    )
}
/// A recording card's same-recording hint as SQL (with `recordings` on, else `NULL`): of its
/// stored pairs (`same_recording_hint`, best first), up to `n`, those whose other recording's
/// artist and length (when it has one) are facts a source states come first, then those whose
/// own page states them. Any page may copy a track's title, artist and length into its markup;
/// that never puts it ahead of a recording a service vouches for.
fn same_recording_sql(unit: &str, type_path: &str, n: u32, recordings: &str) -> String {
    let fact = |name: &str| {
        format!(
            "EXISTS(SELECT 1 FROM resource_fact same_rf WHERE same_rf.resource_id=same_rec.e->>'id' AND same_rf.name='{name}' AND same_rf.expires_at>now() AND same_rf.source NOT IN (SELECT source FROM also_on_source_off))"
        )
    };
    let (artist, duration) = (fact("artist"), fact("duration"));
    format!(
        "CASE WHEN {recordings} AND coalesce({type_path} @> ARRAY['MusicRecording'],false) THEN \
         (SELECT coalesce(jsonb_agg(same_top.e ORDER BY same_top.vouched DESC,same_top.n),'[]'::jsonb) FROM \
         (SELECT same_rec.e,same_rec.n,({artist} AND ({duration} OR NOT EXISTS(SELECT 1 FROM resource same_rr WHERE same_rr.id=same_rec.e->>'id' AND same_rr.doc#>>'{{attributes,duration}}' IS NOT NULL)))::int AS vouched \
         FROM jsonb_array_elements(same_recording_hint({unit},{kept})) WITH ORDINALITY AS same_rec(e,n) \
         ORDER BY vouched DESC,same_rec.n LIMIT {n}) same_top) END",
        kept = crate::same_recording::KEPT,
    )
}
/// Whether event cards (and apps' store cards) carry the same-event hint.
pub(crate) fn same_event(config: &Config) -> bool {
    config.event.same_event_hint == crate::config::SameEventHint::On
}
/// Whether recording cards carry the same-recording hint.
pub(crate) fn same_recording(config: &Config) -> bool {
    config.groups.same_recording_hint == crate::config::SameEventHint::On
}
/// The two hints' switches as SQL literals for `maybe_same_sql`, when either hint is on.
fn hint_flags(config: &Config) -> Option<(&'static str, &'static str)> {
    let literal = |on: bool| if on { "true" } else { "false" };
    (same_event(config) || same_recording(config))
        .then(|| (literal(same_event(config)), literal(same_recording(config))))
}
/// The same-event hint a row carries (`same_event_hint` in SQL): absent for a card that is no
/// event, or when the hint is off.
fn same_events(row: &Value) -> Option<Vec<SameEvent>> {
    let entries = row.get("maybe_same")?.as_array()?;
    Some(
        entries
            .iter()
            .map(|m| {
                // An occurrence without a page of its own names its feed: a person's page for it,
                // never an API endpoint.
                let uri = m["uri"].as_str().unwrap_or_default();
                let uri = crate::event::adapters::cursor::human_page(uri)
                    .unwrap_or_else(|| uri.to_owned());
                SameEvent {
                    id: m["id"].as_str().unwrap_or_default().into(),
                    site: site(&uri, m["site"].as_str(), m["host"].as_str()),
                    uri,
                    start: m["start"].as_str().and_then(|s| s.parse().ok()),
                    score: m["score"].as_f64().unwrap_or_default(),
                }
            })
            .collect(),
    )
}
/// Every credit a card owes, once each, joined with "; ".
fn credits(place: Option<String>, zone: Option<String>) -> Option<String> {
    match (place, zone) {
        (Some(p), Some(z)) if p != z => Some(format!("{p}; {z}")),
        (p, z) => p.or(z),
    }
}
/// The serde name of a unit enum value (`EventStatus::Scheduled` → "scheduled").
fn label<T: Serialize>(v: &Option<T>) -> Option<String> {
    v.as_ref()
        .and_then(|v| serde_json::to_value(v).ok())
        .and_then(|v| v.as_str().map(str::to_owned))
}
/// A card's facts: its official API's fields first, then the also-on sources'; a name both
/// give keeps each value once.
fn merge_facts(
    document: Option<std::collections::BTreeMap<String, String>>,
    sources: Option<std::collections::BTreeMap<String, String>>,
) -> Option<std::collections::BTreeMap<String, String>> {
    let mut merged = document.unwrap_or_default();
    for (name, values) in sources.into_iter().flatten() {
        let joined = match merged.remove(&name) {
            Some(first) => {
                let mut all: Vec<&str> = first.split("; ").collect();
                for value in values.split("; ") {
                    if !all.contains(&value) {
                        all.push(value);
                    }
                }
                all.join("; ")
            }
            None => values,
        };
        merged.insert(name, joined);
    }
    (!merged.is_empty()).then_some(merged)
}
/// A card's `also_on` entries from the `also_on()` rows: a member's site as its card names it, a
/// derived link's service name. For a card's view (`card`, its own URI), a music member whose
/// card is not read yet counts for the service its URL names, as the card itself does: no derived
/// link on that service shows beside it (`also_on()` counts only what the stored cards say), and
/// no entry on the card's own service shows at all.
pub(crate) fn also_on_entries(rows: &Value, card: Option<&str>) -> Vec<AlsoOn> {
    let entries: Vec<AlsoOn> = rows
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let uri = e["uri"].as_str().unwrap_or_default().to_owned();
            let derived = e["derived"] == true;
            let embed = crate::embed::link(&uri).map(|e| e.settled(&[]));
            AlsoOn {
                id: e["id"].as_str().map(str::to_owned),
                refs: Vec::new(),
                site: if derived {
                    e["site"].as_str().map(str::to_owned)
                } else {
                    site(&uri, e["site"].as_str(), e["host"].as_str())
                },
                uri,
                derived,
                via: e["via"].as_str().map(str::to_owned),
                kind: e["kind"].as_str().map(str::to_owned),
                at: e["at"].as_str().and_then(|s| s.parse().ok()),
                embed,
            }
        })
        .collect();
    let Some(card) = card else {
        return entries;
    };
    let taken: std::collections::BTreeSet<String> = std::iter::once(card)
        .chain(
            entries
                .iter()
                .filter(|e| !e.derived && crate::music::parse(&e.uri).is_some())
                .map(|e| e.uri.as_str()),
        )
        .filter_map(service_site)
        .map(|s| s.to_lowercase())
        .collect();
    // The card's own service, by its URL: no other page there shows, tagged or derived, its card
    // read or not (a member's stored service may not be known yet).
    let own = service_site(card).map(|s| s.to_lowercase());
    entries
        .into_iter()
        .filter(|e| own.is_none() || service_site(&e.uri).map(|s| s.to_lowercase()) != own)
        .filter(|e| {
            !e.derived
                || !e
                    .site
                    .as_deref()
                    .is_some_and(|s| taken.contains(&s.to_lowercase()))
        })
        .collect()
}
fn detail(row: &Value) -> Result<ResourceDetail, ApiError> {
    let doc: Option<ResourceMeta> = if row["doc"].get("type").is_some() {
        Some(serde_json::from_value(row["doc"].clone())?)
    } else {
        None
    };
    // The alias rows `read` joins in, not the document's claims; the keys its sources vouch for.
    // A gone social post names none: a spelling's link can carry the post's title.
    let aliases: Vec<String> = serde_json::from_value(row["aliases"].clone())
        .ok()
        .filter(|_| !doc.as_ref().is_some_and(crate::changes::gone_social))
        .unwrap_or_default();
    let keys: Vec<String> = serde_json::from_value(row["keys"].clone()).unwrap_or_default();
    let facts: Option<std::collections::BTreeMap<String, String>> =
        serde_json::from_value(row["facts"].clone()).ok().flatten();
    let details = match &doc {
        Some(d) => Details {
            category: present(d.category.as_deref()),
            address: (!d.address.is_empty()).then(|| serde_json::json!(d.address)),
            bbox: d.bbox,
            tz: present(d.event.tz.as_deref()),
            all_day: d.event.all_day,
            event_status: label(&d.event.event_status),
            attendance: label(&d.event.attendance),
            venue: d.event.venue.as_ref().map(|v| VenueRef {
                name: present(v.name.as_deref()).or_else(|| present(Some(&v.text))),
                id: v.resource_id.clone(),
            }),
            organizer: d.event.organizer.as_ref().and_then(|o| {
                let (name, url) = (present(Some(&o.name)), present(o.url.as_deref()));
                (name.is_some() || url.is_some()).then_some(OrganizerRef { name, url })
            }),
            from: crate::sources::from(d)
                .map(str::to_owned)
                .or_else(|| d.catalogue.as_ref().map(|c| c.catalogue.clone())),
            facts: merge_facts(
                crate::kinds::facts(
                    crate::sources::facts(d)
                        .or_else(|| crate::resolver::pubky_apps::facts(d))
                        .or_else(|| crate::music_sources::card_facts(d))
                        .or_else(|| crate::wikipedia::card_facts(d))
                        .or_else(|| crate::catalogue::join::card_facts(d))
                        .or_else(|| crate::resolver::cards::media_facts(d)),
                    d,
                    Utc::now(),
                ),
                facts,
            ),
            related: d.related.clone(),
            related_total: (!d.related_total.is_empty()).then(|| d.related_total.clone()),
            keys,
            aliases,
            updated_at: row["resolved_at"].as_str().and_then(|s| s.parse().ok()),
            replaced: None,
        },
        None => Details {
            category: None,
            address: None,
            bbox: None,
            tz: None,
            all_day: None,
            event_status: None,
            attendance: None,
            venue: None,
            organizer: None,
            from: None,
            facts,
            related: vec![],
            related_total: None,
            keys,
            aliases,
            updated_at: None,
            replaced: None,
        },
    };
    // The read's card, with up to ten possible duplicates.
    let mut card = card(row)?;
    card.maybe_same = same_events(row);
    let mut details = details;
    fact_credits(&mut card, doc.as_ref(), &mut details.facts);
    Ok(ResourceDetail { card, details })
}
/// A read's credits of the facts it shows: the stored document's credit of its `genre` or
/// `rating` (MusicBrainz's), with that fact; and MusicBrainz's credit of a `genre` fact an also-on
/// source took from MusicBrainz (`music_sources::genre_facts`), from the page its
/// `genre_credit` fact names. That fact is never shown.
fn fact_credits(
    card: &mut Card,
    doc: Option<&ResourceMeta>,
    facts: &mut Option<std::collections::BTreeMap<String, String>>,
) {
    let source_page = facts
        .as_mut()
        .and_then(|f| f.remove(crate::music_sources::GENRE_CREDIT_FACT));
    if facts.as_ref().is_some_and(|f| f.is_empty()) {
        *facts = None;
    }
    let shown = |name: &str| facts.as_ref().is_some_and(|f| f.contains_key(name));
    let stored = doc.map(|d| d.credits.as_slice()).unwrap_or_default();
    for (field, name) in [
        (model::CreditField::Genre, "genre"),
        (model::CreditField::Rating, "rating"),
    ] {
        if !shown(name) {
            continue;
        }
        let credit = stored
            .iter()
            .find(|c| c.field == field)
            .cloned()
            .or_else(|| {
                // Several values of the fact read as one, joined with "; ": its first page.
                let page = source_page.as_deref()?.split("; ").next()?;
                (field == model::CreditField::Genre)
                    .then(|| model::Credit::musicbrainz(field, page))
                    .and_then(model::Credit::bounded)
            });
        if let Some(credit) = credit {
            card.credits.retain(|c| c.field != field);
            card.credits.push(credit);
        }
    }
    card.credits.sort_by_key(|c| c.field);
}
/// The most hosts a search's `host` takes.
pub const SEARCH_HOSTS_MAX: usize = 10;
/// The hosts a search's `host` names (1 to [`SEARCH_HOSTS_MAX`], comma-separated, each at most
/// 256 bytes), each as given but for spaces around it (no URL holds a host with one), without
/// repeats. No host is echoed in the refusal.
fn search_hosts(hosts: &str) -> Result<Vec<String>, ApiError> {
    let names: Vec<&str> = hosts.split(',').map(str::trim).collect();
    if names.len() > SEARCH_HOSTS_MAX || names.iter().any(|n| n.is_empty() || n.len() > 256) {
        return Err(ApiError::bad(format!(
            "host takes 1–{SEARCH_HOSTS_MAX} hosts, comma-separated, each at most 256 bytes"
        )));
    }
    let mut known: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        if !known.iter().any(|k| k == name) {
            known.push(name.to_owned());
        }
    }
    Ok(known)
}
/// The most types a search's `type` takes.
pub const SEARCH_TYPES_MAX: usize = 10;
/// The most types a search's `exclude_type` takes: enough for a client to leave out every type its
/// own groups of types stand for.
pub const SEARCH_EXCLUDED_TYPES_MAX: usize = 50;
/// The types a search's `param` (`type` or `exclude_type`) names (1 to `max`, comma-separated),
/// each as its vocabulary spells it.
fn search_types(param: &str, types: &str, max: usize) -> Result<Vec<String>, ApiError> {
    let names: Vec<&str> = types.split(',').map(str::trim).collect();
    if names.len() > max || names.iter().any(|n| n.is_empty()) {
        return Err(ApiError::bad(format!(
            "{param} takes 1–{max} schema.org types, comma-separated"
        )));
    }
    let mut known = Vec::with_capacity(names.len());
    for name in names {
        let mut path = model::type_path(name);
        let Some(leaf) = path.pop() else {
            // Only a type's name is echoed: a URL or anything else given as a type is not
            // repeated back (it may hold credentials, a query or a fragment).
            let a_name =
                (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric());
            return Err(ApiError::bad(if a_name {
                format!("unknown schema.org type: {name}")
            } else {
                format!("{param} names schema.org types (letters and digits, comma-separated)")
            }));
        };
        if !known.contains(&leaf) {
            known.push(leaf);
        }
    }
    Ok(known)
}

/// Search's `ingredient` terms, lower case.
fn ingredient_terms(q: &SearchQuery) -> Result<Vec<String>, ApiError> {
    let Some(raw) = &q.ingredient else {
        return Ok(vec![]);
    };
    let terms: Vec<String> = raw
        .split(',')
        .map(|t| {
            t.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        })
        .collect();
    let valid = |t: &String| {
        (1..=64).contains(&t.len())
            && t.chars().any(char::is_alphanumeric)
            && t.chars()
                .all(|c| c.is_alphanumeric() || c == ' ' || c == '-')
    };
    if terms.is_empty() || terms.len() > 3 || !terms.iter().all(valid) {
        return Err(ApiError::bad(
            "ingredient is up to 3 comma-separated words of letters, digits, spaces and hyphens",
        ));
    }
    Ok(terms)
}
fn validate_search(q: &SearchQuery) -> Result<Vec<String>, ApiError> {
    ingredient_terms(q)?;
    if q.venue.as_deref().is_some_and(|v| !model::valid_id(v)) {
        return Err(ApiError::bad("venue must be a resource ID"));
    }
    if q.in_collection
        .as_deref()
        .is_some_and(|c| crate::collections::parse(c).is_none())
    {
        return Err(ApiError::bad(
            "in_collection must be a collection post's pubky:// URI",
        ));
    }
    if q.collapse.as_deref().is_some_and(|v| v != "group") {
        return Err(ApiError::bad("collapse must be group"));
    }
    if !(1..=500).contains(&q.limit.unwrap_or(50)) {
        return Err(ApiError::bad("limit must be 1–500"));
    }
    if !matches!(
        q.sort.as_deref(),
        None | Some("relevance" | "activity" | "recent" | "distance" | "start" | "trending")
    ) {
        return Err(ApiError::bad(
            "sort must be relevance, activity, recent, distance, start or trending",
        ));
    }
    if q.sort.as_deref() == Some("relevance") && query_text(q).is_none() {
        return Err(ApiError::bad(
            "sort=relevance ranks by how well q matches; it needs q",
        ));
    }
    if q.related.as_deref().is_some_and(|id| !model::valid_id(id)) {
        return Err(ApiError::bad("related must be a resource ID"));
    }
    if q.related.is_some() && q.sort.is_some() {
        return Err(ApiError::bad("related ranks the rows; it takes no sort"));
    }
    if q.window.is_some() && q.sort.as_deref() != Some("trending") && q.related.is_none() {
        return Err(ApiError::bad(
            "window applies to sort=trending or related only",
        ));
    }
    trend_window(q.window.as_deref())?;
    if !matches!(q.match_mode.as_deref(), None | Some("any" | "all")) {
        return Err(ApiError::bad("match must be any or all"));
    }
    facets_asked(q.facet.as_deref())?;
    for (name, set) in [("reach", &q.reach), ("boost", &q.boost)] {
        if let Some(set) = set {
            if !crate::nexus::reach_kind(set) || q.viewer.is_none() {
                return Err(ApiError::bad(format!(
                    "{name} must be following, friends or wot_2 and requires viewer"
                )));
            }
        }
    }
    if q.boost.is_some() && q.related.is_some() {
        return Err(ApiError::bad("related ranks the rows; it takes no boost"));
    }
    if q.boost.is_some()
        && !matches!(
            q.sort.as_deref(),
            None | Some("relevance" | "activity" | "trending")
        )
    {
        return Err(ApiError::bad(
            "boost applies to the default ranking, sort=relevance or sort=trending",
        ));
    }
    for id in [&q.viewer, &q.author].into_iter().flatten() {
        if !crate::nexus::valid_author(id) {
            return Err(ApiError::bad("invalid author/viewer ID"));
        }
    }
    if let Some(types) = &q.type_name {
        search_types("type", types, SEARCH_TYPES_MAX)?;
    }
    if let Some(types) = &q.exclude_type {
        search_types("exclude_type", types, SEARCH_EXCLUDED_TYPES_MAX)?;
    }
    if let Some(hosts) = &q.host {
        search_hosts(hosts)?;
    }
    for text in [&q.q, &q.category].into_iter().flatten() {
        if text.len() > 256 {
            return Err(ApiError::bad("filter exceeds 256 bytes"));
        }
    }
    let mut tags = q
        .tags
        .as_ref()
        .map(|s| s.split(',').map(str::to_owned).collect::<Vec<_>>())
        .unwrap_or_default();
    tags.sort();
    tags.dedup();
    if tags.len() > 5
        || (q.match_mode.as_deref() == Some("all") && tags.len() > 3)
        || tags.iter().any(|t| t.is_empty() || t.len() > 128)
    {
        return Err(ApiError::bad(
            "tags allows at most 5 labels, or 3 with match=all; each is 1–128 bytes",
        ));
    }
    Ok(tags)
}
/// A text search as the text index reads it: its text, the order its candidates are kept in
/// (the page's own ranking), and the filters the index holds. Postgres applies every filter again
/// and those the index does not hold (`key`, `remote`, `closed`, `ingredient`, exact distances).
fn text_query(
    q: &SearchQuery,
    text: &str,
    tags: &[String],
    spatial: &crate::spatial::Filters,
    at: DateTime<Utc>,
    sort: Option<&str>,
) -> Result<crate::search_index::TextQuery, ApiError> {
    use crate::search_index::TextOrder;
    let list = |types: &Option<String>, name: &str, max: usize| -> Result<Vec<String>, ApiError> {
        types
            .as_deref()
            .map(|t| search_types(name, t, max))
            .transpose()
            .map(Option::unwrap_or_default)
    };
    let trending = sort == Some("trending");
    Ok(crate::search_index::TextQuery {
        text: text.to_owned(),
        order: match sort {
            Some("activity") => Some(TextOrder::Activity),
            Some("recent") | Some("trending") => Some(TextOrder::Recent),
            Some("start") => Some(TextOrder::Start),
            Some("distance") => spatial
                .near
                .map(|(lat, lon, _)| TextOrder::Distance(lat, lon)),
            _ => Some(TextOrder::Relevance),
        },
        at,
        types: list(&q.type_name, "type", SEARCH_TYPES_MAX)?,
        exclude_types: list(&q.exclude_type, "exclude_type", SEARCH_EXCLUDED_TYPES_MAX)?,
        tags: tags.to_vec(),
        all_tags: q.match_mode.as_deref() == Some("all"),
        hosts: q
            .host
            .as_deref()
            .map(search_hosts)
            .transpose()?
            .unwrap_or_default(),
        category: q.category.clone(),
        venue: q.venue.clone(),
        from: spatial.from,
        to: spatial.to,
        started: sort == Some("start"),
        near: spatial.near,
        boxes: spatial.bbox.as_ref().map(|b| b.split()).unwrap_or_default(),
        // A trending row has a reference inside the window.
        referenced_since: if trending {
            Some(at - trend_window(q.window.as_deref())?)
        } else {
            None
        },
        referenced: q.referenced == Some(true),
        // As Postgres' `ILIKE` match: a short text of letters and digits only at word starts.
        inside_words: word_start(text).is_none(),
        open_jobs_at: (q.closed != Some(true)).then_some(at),
        catalogues: vec![],
        labels: false,
    })
}
/// `{unit}` has a reference that counts, in the author and reach scope. With `per_row` (a page
/// of a bounded set of resources) the test is a probe of each row's own references, by index
/// ([`per_row_end`]).
fn push_referenced(
    sql: &mut QueryBuilder<'_, Postgres>,
    unit: &str,
    q: &SearchQuery,
    reach: &Option<crate::nexus::ReachSet>,
    per_row: bool,
) {
    sql.push(format!(
        " AND EXISTS (SELECT 1 FROM effective_reference f WHERE f.resource_id={unit}.id"
    ));
    scope(sql, q, reach);
    sql.push(per_row_end(per_row));
}
/// The end of a test over `effective_reference` by row: with `per_row`, `OFFSET 0` keeps it a
/// subplan, which reads each row's references through the view's branches by index. As a join
/// (Postgres' plan for a plain `EXISTS`) the view's branches can only be read whole: every
/// reference, for a page of a thousand resources as for one of every match.
fn per_row_end(per_row: bool) -> &'static str {
    if per_row {
        " OFFSET 0)"
    } else {
        ")"
    }
}
/// `{unit}` carries the tags (any, or all with `match=all`), in the author and reach scope; with
/// `per_row`, probed per row ([`per_row_end`]).
fn push_tags(
    sql: &mut QueryBuilder<'_, Postgres>,
    unit: &str,
    q: &SearchQuery,
    reach: &Option<crate::nexus::ReachSet>,
    tags: &[String],
    per_row: bool,
) {
    if tags.is_empty() {
        return;
    }
    if q.match_mode.as_deref() == Some("all") {
        for tag in tags {
            sql.push(format!(
                " AND EXISTS (SELECT 1 FROM effective_reference f WHERE f.resource_id={unit}.id AND f.label="
            ))
            .push_bind(tag.clone());
            scope(sql, q, reach);
            sql.push(per_row_end(per_row));
        }
    } else {
        sql.push(format!(
            " AND EXISTS (SELECT 1 FROM effective_reference f WHERE f.resource_id={unit}.id AND f.label=ANY("
        ))
        .push_bind(tags.to_vec())
        .push(")");
        scope(sql, q, reach);
        sql.push(per_row_end(per_row));
    }
}
/// [`push_tags`], where the labels a card built from a catalogue card of `labelled` shows count as
/// its tags too (none: exactly [`push_tags`]). Each condition is one set of IDs, so Postgres reads it
/// as it reads people's tags alone: the links tagged so (in scope), and the few built from a card
/// with such a label (`resource_catalogue_card_idx`). With `per_row`, each row is probed instead:
/// its own tags ([`per_row_end`]), then whether it is built from such a card.
fn push_tags_or_labels(
    sql: &mut QueryBuilder<'_, Postgres>,
    unit: &str,
    q: &SearchQuery,
    reach: &Option<crate::nexus::ReachSet>,
    tags: &[String],
    labelled: &[String],
    per_row: bool,
) {
    if tags.is_empty() {
        return;
    }
    if labelled.is_empty() {
        push_tags(sql, unit, q, reach, tags, per_row);
        return;
    }
    let probe = |sql: &mut QueryBuilder<'_, Postgres>, value: Vec<String>, any: bool| {
        sql.push(format!(
            " AND (EXISTS (SELECT 1 FROM effective_reference f WHERE f.resource_id={unit}.id AND f.label=ANY("
        ))
        .push_bind(value.clone())
        .push(")");
        scope(sql, q, reach);
        sql.push(format!(" OFFSET 0) OR EXISTS (SELECT 1 FROM resource x WHERE x.id={unit}.id AND x.catalogue_card IS NOT NULL AND x.doc->'catalogue'->>'catalogue'=ANY("))
            .push_bind(labelled.to_vec())
            .push(") AND x.doc->'labels'")
            .push(if any { " ?| " } else { " ?& " })
            .push_bind(value)
            .push("::text[]))");
    };
    let one = |sql: &mut QueryBuilder<'_, Postgres>, value: Vec<String>, any: bool| {
        if per_row {
            return probe(sql, value, any);
        }
        sql.push(format!(
            " AND {unit}.id IN (SELECT f.resource_id FROM effective_reference f WHERE f.label=ANY("
        ))
        .push_bind(value.clone())
        .push(")");
        scope(sql, q, reach);
        sql.push(" UNION SELECT x.id FROM resource x WHERE x.catalogue_card IS NOT NULL AND x.doc->'catalogue'->>'catalogue'=ANY(")
            .push_bind(labelled.to_vec())
            .push(") AND x.doc->'labels'")
            .push(if any { " ?| " } else { " ?& " })
            .push_bind(value)
            .push("::text[])");
    };
    if q.match_mode.as_deref() == Some("all") {
        for tag in tags {
            one(sql, vec![tag.clone()], false);
        }
    } else {
        one(sql, tags.to_vec(), true);
    }
}
/// Whether a search may list catalogue cards nobody referenced: not with `referenced=true`, a
/// social filter, an identifier, a venue, a category, a time, a job posting's or a recipe's facts,
/// nor ranked by references in a window or a start (`trending`, `start`), which such a card has
/// none of.
fn catalogue_cards_allowed(q: &SearchQuery, sort: Option<&str>) -> bool {
    q.referenced != Some(true)
        && q.reach.is_none()
        && q.author.is_none()
        && q.related.is_none()
        && q.in_collection.is_none()
        && q.key.is_none()
        && q.venue.is_none()
        && q.category.is_none()
        && q.remote.is_none()
        && q.ingredient.is_none()
        && q.from.is_none()
        && q.to.is_none()
        && !matches!(sort, Some("trending" | "start"))
}
/// A catalogue card as a search unit: its card, its unit ID (the resource ID of its link), its
/// type path, its host, and (from the text index) its relevance and whether its words matched.
struct CardUnit {
    card: i64,
    unit_id: String,
    type_path: String,
    /// The host it is listed under ([`crate::catalogue::card_host`]).
    host: Option<String>,
    /// The web page of a root that is no web link ([`crate::catalogue::root_page`]).
    page: Option<String>,
    /// The units that stand for this card when the search lists them too (`hidden_by`): the
    /// referenced cards built from it or from another catalogue's card sharing its keys, and the
    /// card it is merged into. The page leaves the card out only when one of them is listed.
    hidden_by: Vec<String>,
}
/// The resources of the referenced candidates.
fn candidate_resources(units: &[crate::search_index::Candidate]) -> Vec<String> {
    let mut resources: Vec<String> = units
        .iter()
        .filter(|c| c.card.is_none())
        .map(|c| c.resource_id.clone())
        .collect();
    resources.sort();
    resources.dedup();
    resources
}
/// A catalogue card as [`card_units`] and [`best_known_cards`] read it: ID, link, type,
/// catalogue and keys.
type CardRow = (i64, String, String, String, Vec<String>);
/// The catalogue cards a search may list, each with the units that stand for it (`hidden_by`), and
/// the cards merged into another (`merged`: the card, the card that is the main one).
#[derive(Default)]
struct CardUnits {
    units: Vec<CardUnit>,
    merged: std::collections::HashMap<i64, i64>,
}
/// For catalogue cards `$1`, the referenced cards built from a catalogue card
/// (`resource.catalogue_card`) that stand for each: built from it, or from a card of another
/// catalogue that is on (`$2`) sharing one of its keys (`resource_key` from the catalogue; a card
/// of the same catalogue is another thing there) that names one card in each of the two catalogues
/// (two recordings of one ISRC are two things, and a Wikidata item holding that ISRC stands for
/// neither). Their unit IDs are their IDs. Whether one stands for the card on a page is decided
/// there: only a resource listed on it (a unit of its own, with a reference that counts, through
/// every filter) leaves the card out ([`not_hidden`]). The other holders of the key are read
/// through the key index alone: their catalogue is compared so that no index serves it (`||''`),
/// else a generic plan may read every card of both catalogues to find them.
const REPLACERS: &str = "SELECT c.id,x.id FROM catalogue_card c JOIN resource x ON x.catalogue_card=c.id WHERE c.id=ANY($1) UNION SELECT c.id,x.id FROM catalogue_card c JOIN resource_key k ON k.source='catalogue' AND k.key=ANY(c.keys) JOIN resource x ON x.id=k.resource_id JOIN catalogue_card y ON y.id=x.catalogue_card WHERE c.id=ANY($1) AND y.catalogue<>c.catalogue AND y.catalogue=ANY($2) AND y.keys@>ARRAY[k.key] AND NOT EXISTS(SELECT 1 FROM catalogue_card o WHERE o.keys@>ARRAY[k.key] AND o.catalogue||'' IN (c.catalogue,y.catalogue) AND o.id NOT IN (c.id,y.id))";
/// `units` with the resources that stand for each card ([`REPLACERS`]) added to its `hidden_by`.
async fn with_replacers(
    pool: &PgPool,
    catalogues: &[String],
    mut units: CardUnits,
    deadline: Option<std::time::Instant>,
) -> Result<CardUnits, ApiError> {
    if units.units.is_empty() {
        return Ok(units);
    }
    let ids: Vec<i64> = units.units.iter().map(|u| u.card).collect();
    let joinable: Vec<String> = catalogues
        .iter()
        .filter(|c| c.as_str() != crate::catalogue::Catalogue::Osm.name())
        .cloned()
        .collect();
    let mut tx = begin_read(pool, deadline).await?;
    let pairs: Vec<(i64, String)> = sqlx::query_as(REPLACERS)
        .bind(&ids)
        .bind(&joinable)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| card_read_error(e, deadline))?;
    tx.commit()
        .await
        .map_err(|e| card_read_error(e, deadline))?;
    for (card, resource) in pairs {
        // The row of the card's own link is the card's own unit (`card_unit`): where it is listed
        // the page lists it once already (`DISTINCT ON (unit_id)`, the resource first), and where
        // it is not (resolved but never shared, its last tag removed, an alias) the card is the row.
        if let Some(unit) = units
            .units
            .iter_mut()
            .find(|u| u.card == card && u.unit_id != resource)
        {
            unit.hidden_by.push(resource);
        }
    }
    Ok(units)
}
/// The keys of `rows` (not `url:` keys) that would merge two of them (held by cards of two
/// catalogues among the rows) but name more than one card of one of those catalogues (two
/// MusicBrainz recordings of one ISRC): each with that catalogue. Such a key merges nothing
/// ([`units_of`]). One read for the few keys two catalogues' found cards share, through the key
/// index, at most two cards per key and catalogue of the rows (which are on).
async fn ambiguous_keys(
    pool: &PgPool,
    rows: &[CardRow],
    deadline: Option<std::time::Instant>,
) -> Result<std::collections::HashSet<(String, String)>, ApiError> {
    let mut by_key: std::collections::HashMap<&str, std::collections::BTreeSet<&str>> =
        std::collections::HashMap::new();
    for (_, _, _, catalogue, keys) in rows {
        for key in keys.iter().filter(|k| !k.starts_with("url:")) {
            by_key.entry(key).or_default().insert(catalogue);
        }
    }
    // Each shared key with each catalogue among the rows that holds it (catalogues that are on).
    let (keys, catalogues): (Vec<String>, Vec<String>) = by_key
        .into_iter()
        .filter(|(_, catalogues)| catalogues.len() > 1)
        .flat_map(|(key, catalogues)| {
            catalogues
                .into_iter()
                .map(move |catalogue| (key.to_owned(), catalogue.to_owned()))
        })
        .unzip();
    if keys.is_empty() {
        return Ok(Default::default());
    }
    // Through the key index (the bitmap of a key's cards), at most two cards of the catalogue per
    // key: a key held once is one index entry however many cards the catalogue holds, and a key
    // many cards of the catalogue hold costs two of them. Another catalogue's check of that key
    // goes once through its holders (the key index does not tell catalogues apart). The
    // catalogue is tested outside the key's subquery (`OFFSET 0` keeps it there), so no index
    // of the catalogue's cards is read beside the key's: that would be every card of the
    // catalogue, for each key.
    let ambiguous: Vec<(String, String)> = read_cards(pool, Plan::KeyIndex, deadline, |sql| {
        sql.push("SELECT p.k,p.catalogue FROM unnest(")
            .push_bind(keys.clone())
            .push("::text[],")
            .push_bind(catalogues.clone())
            .push("::text[]) AS p(k,catalogue) CROSS JOIN LATERAL (SELECT count(*) AS n FROM (SELECT 1 FROM (SELECT c.catalogue FROM catalogue_card c WHERE c.keys@>ARRAY[p.k] OFFSET 0) h WHERE h.catalogue=p.catalogue LIMIT 2) two) m WHERE m.n>1");
    })
    .await?;
    Ok(ambiguous.into_iter().collect())
}
/// The cards `rows` names as units, in their order: a card that shares a key naming the thing (not
/// a `url:` key) with a card of a catalogue listed earlier in [`crate::catalogue::Catalogue::ALL`]
/// (Wikidata first) among `rows` is merged into it (it stays a unit, hidden when the card it is
/// merged into is listed, so a filter only the merged card passes still lists the thing), unless
/// the key names more than one card of either catalogue (`ambiguous`, [`ambiguous_keys`]): two
/// MusicBrainz recordings of one ISRC stay two rows beside the Wikidata item holding it. Cards of
/// one catalogue never merge (each is its own thing there), and a merge does not chain.
fn units_of(
    rows: Vec<CardRow>,
    ambiguous: &std::collections::HashSet<(String, String)>,
) -> CardUnits {
    let rank = |catalogue: &str| {
        crate::catalogue::Catalogue::ALL
            .iter()
            .position(|c| c.name() == catalogue)
            .unwrap_or(usize::MAX)
    };
    let one =
        |key: &str, catalogue: &str| !ambiguous.contains(&(key.to_owned(), catalogue.to_owned()));
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|&i| rank(&rows[i].3));
    // Each key of a card kept, with the card and its catalogue.
    let mut held: std::collections::HashMap<&str, (i64, &str)> = std::collections::HashMap::new();
    let mut merged = std::collections::HashMap::new();
    for &i in &order {
        let (id, _, _, catalogue, keys) = &rows[i];
        let named = || keys.iter().filter(|k| !k.starts_with("url:"));
        if let Some(&(into, _)) = named()
            .filter(|k| one(k, catalogue))
            .filter_map(|k| held.get(k.as_str()))
            .find(|(_, other)| other != catalogue)
        {
            merged.insert(*id, into);
            continue;
        }
        for key in named().filter(|k| one(k, catalogue)) {
            held.entry(key.as_str())
                .or_insert((*id, catalogue.as_str()));
        }
    }
    let unit_of: std::collections::HashMap<i64, String> = rows
        .iter()
        .filter_map(|(id, uri, ..)| Some((*id, crate::search_index::card_unit(uri)?)))
        .collect();
    let units = rows
        .iter()
        .filter_map(|(card, uri, type_name, _, _)| {
            Some(CardUnit {
                card: *card,
                unit_id: unit_of.get(card)?.clone(),
                type_path: model::type_path(type_name).join(","),
                host: crate::catalogue::card_host(uri),
                page: crate::catalogue::root_page(uri).map(|(page, _)| page),
                hidden_by: merged
                    .get(card)
                    .and_then(|main| unit_of.get(main))
                    .cloned()
                    .into_iter()
                    .collect(),
            })
        })
        .collect();
    CardUnits { units, merged }
}
/// The catalogue cards among a text search's candidates, of a catalogue that is on.
async fn card_units(
    pool: &PgPool,
    catalogues: &[String],
    found: &[&crate::search_index::Candidate],
) -> Result<CardUnits, ApiError> {
    if found.is_empty() {
        return Ok(CardUnits::default());
    }
    let ids: Vec<i64> = found.iter().filter_map(|c| c.card).collect();
    let mut rows: Vec<CardRow> = sqlx::query_as(
        "SELECT c.id,c.uri,c.type,c.catalogue,c.keys FROM catalogue_card c WHERE c.id=ANY($1) AND c.catalogue=ANY($2)",
    )
    .bind(&ids)
    .bind(catalogues)
    .fetch_all(pool)
    .await
    .map_err(|e| card_read_error(e, None))?;
    // In the candidates' order: the best of a merged unit's cards gives its relevance.
    let at: std::collections::HashMap<i64, usize> =
        ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    rows.sort_by_key(|row| at.get(&row.0).copied().unwrap_or(usize::MAX));
    let ambiguous = ambiguous_keys(pool, &rows, None).await?;
    with_replacers(pool, catalogues, units_of(rows, &ambiguous), None).await
}
/// How many times `cap` of the best known cards a place search without text reads first, keeping
/// those in its circle or box ([`best_known_cards`]).
pub const FAMOUS_PROBE: usize = 2;
/// How many times `cap` cards nearest to its place a search without text reads when the best
/// known it read first hold fewer than `cap` in it ([`best_known_cards`]).
pub const NEAREST_CARDS: usize = 2;
/// The most branches (a catalogue's type or host) one card read without text reads, each in its
/// index's order ([`best_known_cards`]): more go in several reads.
const CARD_BRANCHES: usize = 64;
#[cfg(any(test, feature = "test-util"))]
thread_local! {
    /// Tests: the plans of the card reads without text this thread ran, while recorded.
    static CARD_READ_PLANS: std::cell::RefCell<Option<Vec<Value>>> = const { std::cell::RefCell::new(None) };
}
#[cfg(any(test, feature = "test-util"))]
thread_local! {
    /// Tests: the plans of the search pages' statements this thread ran, while recorded.
    static PAGE_PLANS: std::cell::RefCell<Option<Vec<Value>>> = const { std::cell::RefCell::new(None) };
}
/// Tests: record the plan (`EXPLAIN (ANALYZE, FORMAT JSON)`) of each search page's statement this
/// thread runs from now on (a page whose prefix missed runs more than one), until [`page_plans`]
/// takes them.
#[cfg(any(test, feature = "test-util"))]
pub fn record_page_plans() {
    PAGE_PLANS.with(|p| *p.borrow_mut() = Some(vec![]));
}
/// Tests: the plans recorded since [`record_page_plans`]; recording stops.
#[cfg(any(test, feature = "test-util"))]
pub fn page_plans() -> Vec<Value> {
    PAGE_PLANS.with(|p| p.borrow_mut().take().unwrap_or_default())
}
/// The plan a test records of the page's statement (`record_page_plans`): the statement after
/// `EXPLAIN`, while recorded.
#[cfg(any(test, feature = "test-util"))]
fn page_plan_statement(
    page: &SearchPage<'_>,
    prefix: Option<&RankPrefix>,
) -> Result<Option<QueryBuilder<'static, Postgres>>, ApiError> {
    PAGE_PLANS
        .with(|p| p.borrow().is_some())
        .then(|| page_statement_after(page, prefix, "EXPLAIN (ANALYZE, FORMAT JSON) "))
        .transpose()
}
#[cfg(not(any(test, feature = "test-util")))]
fn page_plan_statement(
    _: &SearchPage<'_>,
    _: Option<&RankPrefix>,
) -> Result<Option<QueryBuilder<'static, Postgres>>, ApiError> {
    Ok(None)
}
/// Keeps `plan` for a test that records the pages' plans.
#[cfg(any(test, feature = "test-util"))]
fn keep_page_plan(plan: Value) {
    PAGE_PLANS.with(|p| {
        if let Some(plans) = p.borrow_mut().as_mut() {
            plans.push(plan);
        }
    });
}
#[cfg(not(any(test, feature = "test-util")))]
fn keep_page_plan(_: Value) {}
/// Tests: record the plan (`EXPLAIN (ANALYZE, FORMAT JSON)`) of each card read without text this
/// thread runs from now on, until [`card_read_plans`] takes them.
#[doc(hidden)]
#[cfg(any(test, feature = "test-util"))]
pub fn record_card_read_plans() {
    CARD_READ_PLANS.with(|p| *p.borrow_mut() = Some(vec![]));
}
/// Tests: the plans recorded since [`record_card_read_plans`]; recording stops.
#[doc(hidden)]
#[cfg(any(test, feature = "test-util"))]
pub fn card_read_plans() -> Vec<Value> {
    CARD_READ_PLANS.with(|p| p.borrow_mut().take().unwrap_or_default())
}
/// A card row read without text, with its `fame`.
type FamedCard = (i64, String, String, String, Vec<String>, f32);
/// The columns of a card read without text.
const CARD_READ_COLUMNS: &str = "c.id,c.uri,c.type,c.catalogue,c.keys,c.fame";
/// How a card read without text is planned ([`read_cards`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// In its indexes' order, as the planner chooses.
    Ordered,
    /// The nearest to a point in the `point` indexes' nearest-first order: the planner would rather
    /// read every card in the circle or box and sort them, which reads far more.
    Nearest,
    /// Through the key index's bitmap alone (no plain index or table scan): a bounded read per
    /// key that the planner would otherwise take in a btree's order, or across the table. The
    /// cards it names are asked of the disk many at a time ([`KEY_INDEX_SETTINGS`]), not one by
    /// one.
    KeyIndex,
}
/// The settings of [`Plan::KeyIndex`]: a bitmap's heap pages are asked for 64 ahead
/// (`effective_io_concurrency`, the server's own when higher), so many cards not in memory take a
/// few disk reads' time, not one each. A server that cannot read ahead has 0 there and refuses
/// any other value: it keeps its own.
const KEY_INDEX_SETTINGS: &str = "SELECT set_config('max_parallel_workers_per_gather','0',true),set_config('enable_indexscan','off',true),set_config('enable_seqscan','off',true),set_config('effective_io_concurrency',CASE current_setting('effective_io_concurrency')::int WHEN 0 THEN 0 ELSE greatest(64,current_setting('effective_io_concurrency')::int) END::text,true)";
/// The rows the statement `build` writes reads, in a transaction of its own planned as `plan`
/// says, never with parallel workers (they take longer to start than a bounded read takes); its
/// plan recorded first while a test asks (`record_card_read_plans`).
async fn read_cards<T>(
    pool: &PgPool,
    plan: Plan,
    deadline: Option<std::time::Instant>,
    build: impl Fn(&mut QueryBuilder<'static, Postgres>),
) -> Result<Vec<T>, ApiError>
where
    T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
{
    let mut tx = begin_read(pool, deadline).await?;
    // The settings in one statement, local to the transaction.
    sqlx::query(match plan {
        Plan::Ordered => "SELECT set_config('max_parallel_workers_per_gather','0',true)",
        Plan::Nearest => "SELECT set_config('max_parallel_workers_per_gather','0',true),set_config('enable_bitmapscan','off',true),set_config('enable_seqscan','off',true)",
        Plan::KeyIndex => KEY_INDEX_SETTINGS,
    })
    .execute(&mut *tx)
    .await
    .map_err(|e| card_read_error(e, deadline))?;
    #[cfg(any(test, feature = "test-util"))]
    if CARD_READ_PLANS.with(|p| p.borrow().is_some()) {
        let mut sql = QueryBuilder::<Postgres>::new("EXPLAIN (ANALYZE, FORMAT JSON) ");
        build(&mut sql);
        let plan: Value = sql
            .build_query_scalar()
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| card_read_error(e, deadline))?;
        CARD_READ_PLANS.with(|p| {
            if let Some(plans) = p.borrow_mut().as_mut() {
                plans.push(plan);
            }
        });
    }
    let mut sql = QueryBuilder::<Postgres>::new("");
    build(&mut sql);
    let rows = sql
        .build_query_as()
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| card_read_error(e, deadline))?;
    tx.commit()
        .await
        .map_err(|e| card_read_error(e, deadline))?;
    Ok(rows)
}
/// A transaction for a search's reads whose every statement stops at `deadline` (a
/// `statement_timeout` of what is left of the search's turn budget, at least 1 ms): a read held
/// up past it is cancelled in Postgres, not left running after the search answered. `None`: as
/// the pool's connections are set.
async fn begin_read(
    pool: &PgPool,
    deadline: Option<std::time::Instant>,
) -> Result<sqlx::Transaction<'static, Postgres>, ApiError> {
    let mut tx = pool.begin().await?;
    keep_to_deadline(&mut tx, deadline).await?;
    Ok(tx)
}
/// Stops each later statement of the transaction on `conn` at `deadline` (a local
/// `statement_timeout` of what is left, [`begin_read`]); with too little left for a read, busy at
/// once ([`card_read_busy`], counted as `budget`), never a statement cancelled as it starts.
/// `None`: as the pool's connections are set.
async fn keep_to_deadline(
    conn: &mut sqlx::PgConnection,
    deadline: Option<std::time::Instant>,
) -> Result<(), ApiError> {
    let Some(deadline) = deadline else {
        return Ok(());
    };
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    if left < std::time::Duration::from_millis(5) {
        crate::telemetry::search_index_busy("budget");
        return Err(card_read_busy());
    }
    sqlx::query("SELECT set_config('statement_timeout',$1,true)")
        .bind(format!("{}ms", left.as_millis()))
        .execute(&mut *conn)
        .await
        .map_err(|e| card_read_error(e, Some(deadline)))?;
    Ok(())
}
/// The error of a read that ran past its search's turn budget ([`begin_read`]): the search
/// answers as a busy text search does, 503 with `Retry-After: 1` ([`text_search_busy`]).
fn card_read_busy() -> ApiError {
    ApiError(StatusCode::SERVICE_UNAVAILABLE, CARD_READ_BUSY.into())
}
/// The message of [`card_read_busy`].
const CARD_READ_BUSY: &str = "text search is busy, try again shortly";
/// Whether `error` is [`card_read_busy`]'s (no other 503).
fn is_card_read_busy(error: &ApiError) -> bool {
    error.0 == StatusCode::SERVICE_UNAVAILABLE && error.1 == CARD_READ_BUSY
}
/// `error` as a search read's error: cancelled by the `statement_timeout` of its turn's budget
/// (`deadline`) it is [`card_read_busy`] (counted as `budget`); without one, cancelled by the
/// pool's, [`search_timed_out`] (counted as `timeout`); else an internal error.
fn card_read_error(error: sqlx::Error, deadline: Option<std::time::Instant>) -> ApiError {
    let cancelled =
        matches!(&error, sqlx::Error::Database(e) if e.code().as_deref() == Some("57014"));
    if !cancelled {
        return error.into();
    }
    if deadline.is_some() {
        crate::telemetry::search_index_busy("budget");
        card_read_busy()
    } else {
        crate::telemetry::search_plain_busy("timeout");
        search_timed_out()
    }
}
/// The error of a read without a turn's budget that ran past the pool's statement timeout (5 s,
/// [`pool_options`]): the search answers 503 with `Retry-After: 1` ([`search_ran_past`]), as a
/// search with no turn does, but its units stay spent: it read.
fn search_timed_out() -> ApiError {
    ApiError(StatusCode::SERVICE_UNAVAILABLE, SEARCH_TIMED_OUT.into())
}
/// The message of [`search_timed_out`].
const SEARCH_TIMED_OUT: &str = "search ran past its time";
/// Whether `error` is [`search_timed_out`]'s (no other 503).
fn is_search_timed_out(error: &ApiError) -> bool {
    error.0 == StatusCode::SERVICE_UNAVAILABLE && error.1 == SEARCH_TIMED_OUT
}
/// One branch of a card read in fame order: a catalogue, and a column equal to a value in it.
type Branch = (String, Option<(&'static str, String)>);
/// The fame and ID of the last card a branch's read looks at ([`CardRead::ends`]); `None` when it
/// looks at every card of the branch.
type CardEnd = Option<(f32, i64)>;
/// The cards of `branch`, as `c`: the table and the branch's own conditions.
fn push_branch(sql: &mut QueryBuilder<'static, Postgres>, (catalogue, extra): &Branch) {
    sql.push("catalogue_card c WHERE c.catalogue=")
        .push_bind(catalogue.clone());
    if let Some((column, value)) = extra {
        sql.push(" AND ")
            .push(*column)
            .push("=")
            .push_bind(value.clone());
    }
}
/// The columns a branch's scanned rows keep for the conditions on them ([`by_fame`]).
const SCAN_COLUMNS: &str = "c.id,c.uri,c.type,c.catalogue,c.keys,c.fame,c.point,c.labels,c.name";
/// How many times `cap` cards one filtered card read without text looks at in all, shared by its
/// branches (each at least [`FAMOUS_PROBE`] times `cap`): a filter its index does not serve
/// (a type in a host's branch, a place in a type's, a type near a place) turns away the rest
/// unread, so no read walks a whole catalogue or every point of an area ([`best_known_cards`]).
pub const CARD_SCAN: usize = 20;
/// The rows each of `branches` looks at: [`CARD_SCAN`] times `cap` shared, at least
/// [`FAMOUS_PROBE`] times `cap` each.
fn scan_per_branch(cap: usize, branches: usize) -> usize {
    (CARD_SCAN * cap / branches.max(1)).max(FAMOUS_PROBE * cap)
}
/// `branches`, each read in fame order with `columns` and the conditions `inner` adds (on `c`),
/// merged in that order: at most `limit` rows in all, as `b`. With `scan`, each branch looks at
/// its `scan` best known cards alone (its index's order) and keeps those through `inner`.
fn by_fame(
    sql: &mut QueryBuilder<'static, Postgres>,
    columns: &str,
    branches: &[Branch],
    inner: &dyn Fn(&mut QueryBuilder<'static, Postgres>),
    limit: usize,
    scan: Option<usize>,
) {
    sql.push("SELECT * FROM (");
    for (i, branch) in branches.iter().enumerate() {
        if i > 0 {
            sql.push(" UNION ALL ");
        }
        sql.push("(SELECT ").push(columns).push(" FROM ");
        if scan.is_some() {
            sql.push("(SELECT ").push(SCAN_COLUMNS).push(" FROM ");
        }
        push_branch(sql, branch);
        if let Some(scan) = scan {
            sql.push(" ORDER BY c.fame DESC,c.id LIMIT ")
                .push_bind(scan as i64)
                .push(") c WHERE true");
        }
        inner(sql);
        sql.push(" ORDER BY c.fame DESC,c.id LIMIT ")
            .push_bind(limit as i64)
            .push(")");
    }
    sql.push(") b ORDER BY b.fame DESC,b.id LIMIT ")
        .push_bind(limit as i64);
}
/// A row of the labels index's read ([`CardRead::label_holders`]): a card, whether every filter
/// lets it in, and whether it is the last one the read looks at.
type LabelHolder = (i64, String, String, String, Vec<String>, f32, bool, bool);
/// Without text: the best known catalogue cards (by `fame`; by distance with `sort=distance`)
/// the filters let in, at most `cap`. Each read stops after a bounded number of rows, and reads
/// catalogue by catalogue, so the cards of a catalogue switched off but not dropped are never
/// read, but for the labels index's read: there that catalogue's cards holding the labels count
/// toward its [`CARD_SCAN`] times `cap` like any other (so dropping the catalogue, `pinakesd
/// catalogue drop`, gives a rare label's cards that room back):
/// - With excluded types, or more types than one read has branches across the catalogues: first
///   the types each catalogue's cards have (one probe of the `(catalogue, type, fame, id)` index
///   per type, [`catalogue_types`]); a catalogue none of whose types the filters let in is not
///   read, and the others are read by the types let in. A few types are read type by type in
///   every catalogue (a branch of a type a catalogue lacks reads nothing).
/// - With `near`, `bbox` or `tags`: the [`FAMOUS_PROBE`] times `cap` best known cards (the
///   `(catalogue, fame, id)` index in order) and those of them through every filter kept, the
///   whole answer when they are `cap`. When they are fewer: with `tags`, the best known of the
///   first [`CARD_SCAN`] times `cap` cards holding them the labels index gives, the place and the
///   other filters checked on those alone; when these are every card holding the labels (a rare
///   label), they are the whole answer, and no read below runs: it could only find them again.
///   For a common label, also those holding it among each catalogue's best known (its fame index,
///   a bounded number of cards); with a place, the [`NEAREST_CARDS`] times `cap` cards nearest to
///   the circle's or each box's centre in it (the `point` indexes); with a type or host filter, the
///   best known of each type (or host) let in, kept in the place (the types or hosts sharing
///   [`CARD_SCAN`] times `cap` cards); the best known of all. Each of these follow-up reads runs
///   only while fewer than `cap` cards were found. With `sort=distance` and `near`, the `cap` nearest.
/// - With types (or excluded types): each catalogue's type let in, in the `(catalogue, type,
///   fame, id)` index's order, [`CARD_BRANCHES`] branches a read.
/// - With hosts: each catalogue's host in the `(catalogue, catalogue_card_host(uri), fame, id)`
///   index's order.
/// - Else each catalogue in the `(catalogue, fame, id)` index's order.
///
/// A branch whose index does not serve every filter looks at a bounded number of its cards
/// ([`CARD_SCAN`]); the nearest reads with a filter look at that many nearest. The branches of
/// one read are merged in their order, so it stops after `cap` rows. The nearest reads go one
/// branch per catalogue in its own `point` index (partial, `WHERE catalogue=…`); with `near` or
/// `bbox` only the catalogues whose cards have places are read.
///
/// With `inside` (a text of one character found inside names, which the text index leaves to
/// Postgres): only the [`FAMOUS_PROBE`] times `cap` best known cards of each catalogue are read
/// (each catalogue's own, not of all together), in fame order, and those whose name holds the
/// character kept (with every filter and the place); other names are not read, as a link's are
/// not.
///
/// Every read stops at `deadline` (the search's turn budget, [`begin_read`]): past it the search
/// answers 503 ([`card_read_busy`]).
#[allow(clippy::too_many_arguments)]
async fn best_known_cards(
    pool: &PgPool,
    q: &SearchQuery,
    tags: &[String],
    spatial: &crate::spatial::Filters,
    catalogues: &[String],
    sort: Option<&str>,
    cap: usize,
    inside: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> Result<CardUnits, ApiError> {
    let placed = spatial.near.is_some() || spatial.bbox.is_some();
    // In a place only the catalogues whose cards have one are read.
    let read = catalogues.iter().filter(|c| !placed || has_places(c));
    let read: Vec<String> = read.cloned().collect();
    let Some(read) = CardRead::new(pool, q, tags, spatial, &read, cap, deadline).await? else {
        return Ok(CardUnits::default());
    };
    let mut rows = match (sort, spatial.near) {
        (Some("distance"), Some(near)) if inside.is_none() => read.nearest_first(near).await?,
        _ if placed || inside.is_some() || !tags.is_empty() => read.kept_among_many(inside).await?,
        _ => read.by_index().await?,
    };
    by_fame_once(&mut rows);
    rows.truncate(cap);
    let rows: Vec<CardRow> = rows
        .into_iter()
        .map(|(id, uri, type_name, catalogue, keys, _)| (id, uri, type_name, catalogue, keys))
        .collect();
    let ambiguous = ambiguous_keys(pool, &rows, deadline).await?;
    with_replacers(pool, catalogues, units_of(rows, &ambiguous), deadline).await
}
/// Whether the cards of `catalogue` have places ([`crate::catalogue::Catalogue::placed`]).
fn has_places(catalogue: &str) -> bool {
    crate::catalogue::Catalogue::parse(catalogue).is_some_and(|c| c.placed())
}
/// `rows` best known first, each card once.
fn by_fame_once(rows: &mut Vec<FamedCard>) {
    rows.sort_by(|a, b| b.5.total_cmp(&a.5).then(a.0.cmp(&b.0)));
    rows.dedup_by_key(|r| r.0);
}
/// The reads of [`best_known_cards`]: the filters of the search as a card is checked by them, and
/// the index branches they let in.
struct CardRead<'a> {
    pool: &'a PgPool,
    deadline: Option<std::time::Instant>,
    cap: usize,
    spatial: &'a crate::spatial::Filters,
    tags: &'a [String],
    /// `match=all`: a card holds every tag, not any.
    all_labels: bool,
    /// The types let in, and the types left out, each with its subtypes.
    types: Option<Vec<String>>,
    excluded: Option<Vec<String>>,
    hosts: Option<Vec<String>>,
    /// The catalogues read: those whose cards the filters may let in.
    catalogues: Vec<String>,
    /// Each catalogue's type let in, with a type filter or excluded types; `None` too when a
    /// catalogue has more types than are probed.
    typed: Option<Vec<Branch>>,
}
impl<'a> CardRead<'a> {
    /// The search's card reads; `None` when its types leave no catalogue a card to list.
    async fn new(
        pool: &'a PgPool,
        q: &SearchQuery,
        tags: &'a [String],
        spatial: &'a crate::spatial::Filters,
        catalogues: &[String],
        cap: usize,
        deadline: Option<std::time::Instant>,
    ) -> Result<Option<CardRead<'a>>, ApiError> {
        let types = q
            .type_name
            .as_deref()
            .map(|t| search_types("type", t, SEARCH_TYPES_MAX).map(|t| model::subtypes(&t)))
            .transpose()?;
        let excluded = q
            .exclude_type
            .as_deref()
            .map(|t| {
                search_types("exclude_type", t, SEARCH_EXCLUDED_TYPES_MAX)
                    .map(|t| model::subtypes(&t))
            })
            .transpose()?;
        let hosts = q.host.as_deref().map(search_hosts).transpose()?;
        let let_in = types_let_in(pool, catalogues, &types, &excluded, deadline).await?;
        if let_in.is_empty() {
            return Ok(None);
        }
        let typed: Option<Vec<Branch>> = (types.is_some() || excluded.is_some())
            .then(|| {
                let mut branches = vec![];
                for (catalogue, kept) in &let_in {
                    let types = kept.clone().or_else(|| types.clone())?;
                    branches.extend(
                        types
                            .into_iter()
                            .map(|t| (catalogue.clone(), Some(("c.type", t)))),
                    );
                }
                Some(branches)
            })
            .flatten();
        Ok(Some(CardRead {
            pool,
            deadline,
            cap,
            spatial,
            tags,
            all_labels: q.match_mode.as_deref() == Some("all"),
            types,
            excluded,
            hosts,
            catalogues: let_in.into_iter().map(|(c, _)| c).collect(),
            typed,
        }))
    }
    /// Every filter but the place and the catalogue, on `c`: the types unless `one_type` (each
    /// branch's own), the hosts unless `one_host`.
    fn filters(&self, sql: &mut QueryBuilder<'static, Postgres>, one_type: bool, one_host: bool) {
        if let Some(types) = self.types.as_ref().filter(|_| !one_type) {
            sql.push(" AND c.type=ANY(")
                .push_bind(types.clone())
                .push(")");
        }
        if let Some(types) = &self.excluded {
            sql.push(" AND NOT c.type=ANY(")
                .push_bind(types.clone())
                .push(")");
        }
        if !self.tags.is_empty() {
            sql.push(" AND ");
            self.labelled(sql);
        }
        if let Some(hosts) = self.hosts.as_ref().filter(|_| !one_host) {
            sql.push(" AND catalogue_card_host(c.uri)=ANY(")
                .push_bind(hosts.clone())
                .push(")");
        }
    }
    /// `c` holds the tags among its labels.
    fn labelled(&self, sql: &mut QueryBuilder<'static, Postgres>) {
        sql.push(if self.all_labels {
            "c.labels@>"
        } else {
            "c.labels&&"
        })
        .push_bind(self.tags.to_vec());
    }
    /// Some filter other than the place and the catalogue is set.
    fn filtered(&self) -> bool {
        self.types.is_some()
            || self.excluded.is_some()
            || self.hosts.is_some()
            || !self.tags.is_empty()
    }
    /// ` AND` the place, on `c`.
    fn place(&self, sql: &mut QueryBuilder<'static, Postgres>) {
        if let Some(near) = self.spatial.near {
            push_circle(sql, near);
        }
        if let Some(bbox) = &self.spatial.bbox {
            push_boxes(sql, &bbox.split());
        }
    }
    /// A branch per catalogue.
    fn each(&self) -> Vec<Branch> {
        self.catalogues.iter().map(|c| (c.clone(), None)).collect()
    }
    /// Each catalogue's host, each its own branch (at most 10 hosts of 7 catalogues).
    fn host_branches(&self) -> Option<Vec<Branch>> {
        let hosts = self.hosts.as_ref()?;
        Some(
            self.catalogues
                .iter()
                .flat_map(|c| {
                    hosts
                        .iter()
                        .map(move |h| (c.clone(), Some(("catalogue_card_host(c.uri)", h.clone()))))
                })
                .collect(),
        )
    }
    /// The best known of `branches` through every filter (no place), each branch in its index's
    /// order looking at its share of [`CARD_SCAN`] times `cap` cards, at least [`FAMOUS_PROBE`]
    /// times `cap`, [`CARD_BRANCHES`] a read: it stops at the first `cap` let in.
    async fn branches(
        &self,
        branches: Vec<Branch>,
        one_type: bool,
        one_host: bool,
    ) -> Result<Vec<FamedCard>, ApiError> {
        let scan = scan_per_branch(self.cap, branches.len());
        let mut rows: Vec<FamedCard> = vec![];
        for part in branches.chunks(CARD_BRANCHES) {
            rows.extend(
                read_cards::<FamedCard>(self.pool, Plan::Ordered, self.deadline, |sql| {
                    by_fame(
                        sql,
                        CARD_READ_COLUMNS,
                        part,
                        &|sql| self.filters(sql, one_type, one_host),
                        self.cap,
                        Some(scan),
                    )
                })
                .await?,
            );
        }
        Ok(rows)
    }
    /// The best known, through every filter and the place, of the `scan` best known cards of each
    /// of `branches`, [`CARD_BRANCHES`] a read. Few of them are let in, so all are looked at: the
    /// index says where each branch's end ([`Self::ends`]), then their rows are read together.
    async fn kept_of_best(
        &self,
        branches: &[Branch],
        scan: usize,
        inside: Option<&str>,
    ) -> Result<Vec<FamedCard>, ApiError> {
        let mut rows = vec![];
        for part in branches.chunks(CARD_BRANCHES) {
            let ends = self.ends(part, scan).await?;
            rows.extend(self.kept_down_to(part, &ends, scan, inside).await?);
        }
        Ok(rows)
    }
    /// The fame and ID of the `scan`th best known card of each of `branches`, by the index alone;
    /// `None` for a branch of fewer cards.
    async fn ends(&self, branches: &[Branch], scan: usize) -> Result<Vec<CardEnd>, ApiError> {
        let found: Vec<(i32, f32, i64)> =
            read_cards(self.pool, Plan::Ordered, self.deadline, |sql| {
                for (i, branch) in branches.iter().enumerate() {
                    sql.push(if i > 0 {
                        " UNION ALL (SELECT "
                    } else {
                        "(SELECT "
                    })
                    .push_bind(i as i32)
                    .push(",c.fame,c.id FROM ");
                    push_branch(sql, branch);
                    sql.push(" ORDER BY c.fame DESC,c.id OFFSET ")
                        .push_bind(scan as i64 - 1)
                        .push(" LIMIT 1)");
                }
            })
            .await?;
        let mut ends = vec![None; branches.len()];
        for (i, fame, id) in found {
            ends[i as usize] = Some((fame, id));
        }
        Ok(ends)
    }
    /// The best known, through every filter and the place (and, with `inside`, its name holding
    /// that text), of the cards of `branches` down to each one's end, at most `scan` of each: a
    /// range of the index per branch, whose rows are asked of the disk many at a time
    /// ([`KEY_INDEX_SETTINGS`]), not one by one in fame order.
    async fn kept_down_to(
        &self,
        branches: &[Branch],
        ends: &[CardEnd],
        scan: usize,
        inside: Option<&str>,
    ) -> Result<Vec<FamedCard>, ApiError> {
        read_cards(self.pool, Plan::KeyIndex, self.deadline, |sql| {
            sql.push("SELECT ").push(CARD_READ_COLUMNS).push(" FROM (");
            for (i, (branch, end)) in branches.iter().zip(ends).enumerate() {
                sql.push(if i > 0 {
                    " UNION ALL (SELECT "
                } else {
                    "(SELECT "
                })
                .push(SCAN_COLUMNS)
                .push(" FROM ");
                push_branch(sql, branch);
                if let Some((fame, id)) = end {
                    sql.push(" AND (c.fame>")
                        .push_bind(*fame)
                        .push(" OR (c.fame=")
                        .push_bind(*fame)
                        .push(" AND c.id<=")
                        .push_bind(*id)
                        .push("))");
                }
                sql.push(" LIMIT ").push_bind(scan as i64).push(")");
            }
            sql.push(") c WHERE true");
            self.filters(sql, false, false);
            if let Some(text) = inside {
                sql.push(" AND c.name ILIKE ")
                    .push_bind(like_anywhere(text));
            }
            self.place(sql);
            sql.push(" ORDER BY c.fame DESC,c.id LIMIT ")
                .push_bind(self.cap as i64);
        })
        .await
    }
    /// One branch per catalogue (and box), each its `limit` nearest to the centre in its own
    /// index; with a filter, of its `scan` nearest.
    fn nearest_branches(
        &self,
        sql: &mut QueryBuilder<'static, Postgres>,
        columns: &str,
        limit: i64,
    ) {
        let spatial = self.spatial;
        // Each catalogue's name as a literal: the planner matches it to that catalogue's partial
        // `point` indexes, which a bound value (a generic plan) would not.
        let literals: Vec<String> = self
            .catalogues
            .iter()
            .filter_map(|c| crate::catalogue::Catalogue::parse(c))
            .map(|c| format!("'{}'", c.name()))
            .collect();
        let boxes: Vec<Option<[f64; 4]>> = match (&spatial.near, &spatial.bbox) {
            (None, Some(bbox)) => bbox.split().into_iter().map(Some).collect(),
            _ => vec![None],
        };
        let scan = self
            .filtered()
            .then(|| scan_per_branch(self.cap, literals.len() * boxes.len()) as i64);
        // Nearest first to the circle's centre, or to the box's.
        let order = |sql: &mut QueryBuilder<'static, Postgres>, b: Option<[f64; 4]>| match (
            spatial.near,
            b,
        ) {
            (Some(near), _) => {
                sql.push(" ORDER BY c.point::geography<->ST_SetSRID(ST_MakePoint(")
                    .push_bind(near.1)
                    .push(",")
                    .push_bind(near.0)
                    .push("),4326)::geography");
            }
            (None, Some(b)) => {
                sql.push(" ORDER BY c.point<->ST_SetSRID(ST_MakePoint(")
                    .push_bind((b[0] + b[2]) / 2.0)
                    .push(",")
                    .push_bind((b[1] + b[3]) / 2.0)
                    .push("),4326)");
            }
            (None, None) => {}
        };
        let mut first = true;
        for literal in &literals {
            for b in &boxes {
                if !first {
                    sql.push(" UNION ALL ");
                }
                first = false;
                sql.push("(SELECT ").push(columns).push(" FROM ");
                if scan.is_some() {
                    sql.push("(SELECT ").push(SCAN_COLUMNS).push(" FROM ");
                }
                sql.push("catalogue_card c WHERE c.catalogue=")
                    .push(literal.as_str());
                if scan.is_none() {
                    self.filters(sql, false, false);
                }
                match (spatial.near, b) {
                    (Some(near), _) => {
                        push_circle(sql, near);
                        if let Some(bbox) = &spatial.bbox {
                            push_boxes(sql, &bbox.split());
                        }
                    }
                    (None, Some(b)) => push_boxes(sql, std::slice::from_ref(b)),
                    (None, None) => {}
                }
                order(sql, *b);
                if let Some(scan) = scan {
                    sql.push(" LIMIT ").push_bind(scan).push(") c WHERE true");
                    self.filters(sql, false, false);
                    order(sql, *b);
                }
                sql.push(" LIMIT ").push_bind(limit).push(")");
            }
        }
    }
    /// `sort=distance`: the nearest in the circle, each catalogue's in its own geography index,
    /// then in that order with the card ID for equal distances.
    async fn nearest_first(&self, near: (f64, f64, f64)) -> Result<Vec<FamedCard>, ApiError> {
        let cap = self.cap as i64;
        read_cards(self.pool, Plan::Nearest, self.deadline, |sql| {
            sql.push("SELECT c.id,c.uri,c.type,c.catalogue,c.keys,c.fame FROM (");
            self.nearest_branches(
                sql,
                "c.id,c.uri,c.type,c.catalogue,c.keys,c.fame,c.point",
                cap,
            );
            sql.push(") c ORDER BY c.point::geography<->ST_SetSRID(ST_MakePoint(")
                .push_bind(near.1)
                .push(",")
                .push_bind(near.0)
                .push("),4326)::geography,c.id LIMIT ")
                .push_bind(cap);
        })
        .await
    }
    /// With a place, tags or one character (`inside`), which no index of the best known serves:
    /// the best known first, kept when through every filter, then, while they are fewer than
    /// `cap`, the reads those filters have an index for.
    async fn kept_among_many(&self, inside: Option<&str>) -> Result<Vec<FamedCard>, ApiError> {
        let mut rows = self.famous(inside).await?;
        if rows.len() >= self.cap || inside.is_some() {
            return Ok(rows);
        }
        if !self.tags.is_empty() {
            let (held, every_holder) = self.label_holders().await?;
            rows.extend(held);
            // Every card holding the labels was looked at, through every filter: the reads below
            // could only find some of them again, a card at a time in an order that has nothing to
            // do with where the cards are stored.
            if every_holder {
                return Ok(rows);
            }
            // A common label's cards among each catalogue's best known, a bounded number of cards
            // looked at, in the place.
            let each = self.each();
            let scan = scan_per_branch(self.cap, each.len());
            rows.extend(self.kept_of_best(&each, scan, None).await?);
        }
        // The rows so far, each card once: the reads below run only while they are fewer than
        // `cap`.
        let full = |rows: &mut Vec<FamedCard>| {
            by_fame_once(rows);
            rows.len() >= self.cap
        };
        if (self.spatial.near.is_some() || self.spatial.bbox.is_some()) && !full(&mut rows) {
            // Fewer: the nearest to the circle's centre, or to each box's, in it too (in the
            // index's nearest-first order: at equal distances at the end, either may be read),
            // those through every filter among a bounded number of them.
            let nearest = (NEAREST_CARDS * self.cap) as i64;
            rows.extend(
                read_cards::<FamedCard>(self.pool, Plan::Nearest, self.deadline, |sql| {
                    sql.push("SELECT * FROM (");
                    self.nearest_branches(sql, CARD_READ_COLUMNS, nearest);
                    sql.push(") b");
                })
                .await?,
            );
        }
        // Still fewer, with a type or host filter: also the best known of each type (or host) let
        // in, kept in the place and through the labels: a rare type in an area dense with others.
        // The branches share [`CARD_SCAN`] times `cap` cards.
        if let Some(branches) = self.typed.clone().or_else(|| self.host_branches()) {
            if !full(&mut rows) {
                let scan = (CARD_SCAN * self.cap / branches.len().max(1)).max(1);
                rows.extend(self.kept_of_best(&branches, scan, None).await?);
            }
        }
        Ok(rows)
    }
    /// The best known cards kept when in the place and through every filter. A place or a tag
    /// takes the best known of all catalogues together; one character (`inside`) each catalogue's
    /// own, so a catalogue of lesser known cards still lists its matches.
    async fn famous(&self, inside: Option<&str>) -> Result<Vec<FamedCard>, ApiError> {
        let each = self.each();
        let probe = FAMOUS_PROBE * self.cap;
        if inside.is_some() {
            return self.kept_of_best(&each, probe, inside).await;
        }
        // The last of all catalogues' best known together ends every catalogue's.
        let last: Vec<(f32, i64)> = read_cards(self.pool, Plan::Ordered, self.deadline, |sql| {
            sql.push("SELECT * FROM (");
            by_fame(sql, "c.fame,c.id", &each, &|_| {}, probe, None);
            sql.push(") b ORDER BY b.fame DESC,b.id OFFSET ")
                .push_bind(probe as i64 - 1)
                .push(" LIMIT 1");
        })
        .await?;
        let ends = vec![last.first().copied(); each.len()];
        self.kept_down_to(&each, &ends, probe, None).await
    }
    /// The best known of the first [`CARD_SCAN`] times `cap` cards holding the labels, through the
    /// labels index alone, the place and every other filter checked on those alone, so a common
    /// label in a small place looks at no more (a label on more cards gives the best known of
    /// those read first, never all of them); and whether these were every card holding the labels.
    /// The index still lists every holder before the limit: its bitmap grows with the label's
    /// cards (`stepF` PERF).
    async fn label_holders(&self) -> Result<(Vec<FamedCard>, bool), ApiError> {
        let most = (CARD_SCAN * self.cap) as i64;
        let mut read: Vec<LabelHolder> =
            read_cards(self.pool, Plan::KeyIndex, self.deadline, |sql| {
                // The last holder the read looks at is given whether or not it is kept: without
                // one the index had no more.
                sql.push("SELECT * FROM (SELECT ")
                    .push(CARD_READ_COLUMNS)
                    // The catalogues that are on are kept among those read, so the cards of one
                    // switched off but not dropped count toward the limit: they cost the read no
                    // more than any other card.
                    .push(",coalesce(c.catalogue=ANY(")
                    .push_bind(self.catalogues.clone())
                    .push(")");
                self.filters(sql, false, false);
                self.place(sql);
                sql.push(",false) AS kept,c.nth=")
                    .push_bind(most)
                    .push(" AS last FROM (SELECT ")
                    .push(SCAN_COLUMNS)
                    .push(",row_number() OVER () AS nth FROM catalogue_card c WHERE ");
                self.labelled(sql);
                sql.push(" LIMIT ")
                    .push_bind(most)
                    .push(") c) h WHERE h.kept OR h.last ORDER BY h.last DESC,h.fame DESC,h.id LIMIT ")
                    .push_bind(self.cap as i64 + 1);
            })
            .await?;
        let every_holder = !read.iter().any(|(.., last)| *last);
        read.retain(|(.., kept, _)| *kept);
        let held = read
            .into_iter()
            .map(|(id, uri, type_name, catalogue, keys, fame, ..)| {
                (id, uri, type_name, catalogue, keys, fame)
            })
            .collect();
        Ok((held, every_holder))
    }
    /// The catalogues whose own read ([`Self::branches`] over [`Self::each`]) looked at its share
    /// of cards and ended before the last of `found`, a full read: excluded types fill its best
    /// known, and a card past them may belong before that last one. None for one catalogue: its
    /// own cards filled the read.
    async fn cut_short(&self, found: &[FamedCard]) -> Result<Vec<String>, ApiError> {
        let each = self.each();
        // In fame order, then by ID, as the read merges them.
        let before = |a: (f32, i64), b: (f32, i64)| a.0 > b.0 || (a.0 == b.0 && a.1 < b.1);
        let places = found.iter().map(|(id, .., fame)| (*fame, *id));
        let Some(last) = places.reduce(|a, b| if before(a, b) { b } else { a }) else {
            return Ok(vec![]);
        };
        if each.len() < 2 {
            return Ok(vec![]);
        }
        let ends = self
            .ends(&each, scan_per_branch(self.cap, each.len()))
            .await?;
        let short = each.into_iter().zip(ends);
        let short = short.filter(|(_, end)| end.is_some_and(|end| before(end, last)));
        Ok(short.map(|((catalogue, _), _)| catalogue).collect())
    }
    /// Without a place or tags: the best known by the index of what is asked, a type's, a host's
    /// or a catalogue's.
    async fn by_index(&self) -> Result<Vec<FamedCard>, ApiError> {
        if let Some(branches) = self.typed.clone() {
            if self.excluded.is_some() && self.types.is_none() {
                // Fast path for `exclude_type` alone: try one fame-ordered read per remaining
                // catalogue first, falling back to per-type branches only when fewer than `cap`
                // cards match, or for the catalogues whose read ended above the last of them.
                let mut found = self.branches(self.each(), false, false).await?;
                let mut branches = branches;
                if found.len() >= self.cap {
                    let short = self.cut_short(&found).await?;
                    branches.retain(|(catalogue, _)| short.contains(catalogue));
                }
                if !branches.is_empty() {
                    found.extend(self.branches(branches, true, false).await?);
                }
                return Ok(found);
            }
            // Types (with a host as a filter of each type's branch).
            return self.branches(branches, true, false).await;
        }
        if let Some(branches) = self.host_branches() {
            return self.branches(branches, false, true).await;
        }
        self.branches(self.each(), false, false).await
    }
}
/// Each of `catalogues` with a card the types let in may name, with a type filter or excluded
/// types its types let in, of those its cards have: a catalogue left with none is not read
/// (`exclude_type=Thing` reads no card), and the others by those types. `None` for a catalogue of
/// more types than are probed: read with the filters as they are. Probed only where it narrows
/// the reads: with excluded types, or with more types than one read has branches across the
/// catalogues; a few types are read type by type as they are.
async fn types_let_in(
    pool: &PgPool,
    catalogues: &[String],
    types: &Option<Vec<String>>,
    excluded: &Option<Vec<String>>,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<(String, Option<Vec<String>>)>, ApiError> {
    let probe = excluded.is_some()
        || types
            .as_ref()
            .is_some_and(|t| t.len() * catalogues.len() > CARD_BRANCHES);
    if !probe {
        return Ok(catalogues.iter().map(|c| (c.clone(), None)).collect());
    }
    let wanted: Option<std::collections::HashSet<&String>> =
        types.as_ref().map(|t| t.iter().collect());
    let unwanted: std::collections::HashSet<&String> = excluded.iter().flatten().collect();
    let mut let_in = vec![];
    for (catalogue, present) in catalogues
        .iter()
        .zip(catalogue_types(pool, catalogues, deadline).await?)
    {
        let Some(present) = present else {
            let_in.push((catalogue.clone(), None));
            continue;
        };
        let kept: Vec<String> = present
            .into_iter()
            .filter(|t| wanted.as_ref().is_none_or(|w| w.contains(t)))
            .filter(|t| !unwanted.contains(t))
            .collect();
        if !kept.is_empty() {
            let_in.push((catalogue.clone(), Some(kept)));
        }
    }
    Ok(let_in)
}
/// The most types of one catalogue [`catalogue_types`] reads.
const CATALOGUE_TYPES_MAX: i64 = 256;
/// Each catalogue's database name, `catalogue_state.updated_at` (epoch when no state row exists
/// yet), and whether a run is currently active.
async fn catalogue_marks(
    pool: &PgPool,
    catalogues: &[String],
    deadline: Option<std::time::Instant>,
) -> Result<Vec<(String, String, DateTime<Utc>, bool)>, ApiError> {
    read_cards(pool, Plan::Ordered, deadline, |sql| {
        // A catalogue without a state row (never run) as at the epoch, until it has one.
        sql.push("SELECT current_database()::text,c.name,coalesce(s.updated_at,'epoch'),coalesce(s.run IS NOT NULL,false) FROM unnest(")
            .push_bind(catalogues.to_vec())
            .push("::text[]) AS c(name) LEFT JOIN catalogue_state s ON s.catalogue=c.name");
    })
    .await
}
/// The types the cards of each of `catalogues` have: one probe of the `(catalogue, type, fame,
/// id)` index per type (each the next type after the last), read again only after the
/// catalogue's cards changed; `None` for a catalogue of more than [`CATALOGUE_TYPES_MAX`].
async fn catalogue_types(
    pool: &PgPool,
    catalogues: &[String],
    deadline: Option<std::time::Instant>,
) -> Result<Vec<Option<Vec<String>>>, ApiError> {
    // Each catalogue's state row moves (`updated_at`) with every write of its cards: the types
    // read for the same row are read again only after it moved; while a run writes the
    // catalogue (each of its batches moves the row), only after [`CATALOGUE_TYPES_FRESH`].
    let marks = catalogue_marks(pool, catalogues, deadline).await?;
    let mark = |catalogue: &str| {
        marks
            .iter()
            .find(|(_, c, _, _)| c == catalogue)
            .map(|(db, c, at, running)| ((db.clone(), c.clone()), *at, *running))
    };
    let mut known: Vec<Option<Option<Vec<String>>>> = catalogues
        .iter()
        .map(|c| {
            let (key, at, running) = mark(c)?;
            let cache = CATALOGUE_TYPES.lock().ok()?;
            cache
                .get(&key)
                .filter(|(read_at, read, _)| {
                    *read_at == at || (running && read.elapsed() < CATALOGUE_TYPES_FRESH)
                })
                .map(|(_, _, types)| types.clone())
        })
        .collect();
    let unknown: Vec<String> = catalogues
        .iter()
        .zip(&known)
        .filter(|(_, k)| k.is_none())
        .map(|(c, _)| c.clone())
        .collect();
    if !unknown.is_empty() {
        let read = probe_catalogue_types(pool, &unknown, deadline).await?;
        let mut read = unknown.iter().zip(read);
        for (catalogue, slot) in catalogues.iter().zip(known.iter_mut()) {
            if slot.is_some() {
                continue;
            }
            let Some((_, types)) = read.next() else { break };
            if let (Some((key, at, _)), Ok(mut cache)) = (mark(catalogue), CATALOGUE_TYPES.lock()) {
                if cache.len() >= CATALOGUE_TYPES_KEPT {
                    cache.clear();
                }
                cache.insert(key, (at, std::time::Instant::now(), types.clone()));
            }
            *slot = Some(types);
        }
    }
    Ok(known.into_iter().map(Option::flatten).collect())
}
/// How many (database, catalogue) entries [`CATALOGUE_TYPES`] keeps before it starts over.
const CATALOGUE_TYPES_KEPT: usize = 256;
/// How long the types read while a run writes the catalogue are kept ([`catalogue_types`]): a
/// type new to the catalogue in that run is read by the next search after it.
const CATALOGUE_TYPES_FRESH: std::time::Duration = std::time::Duration::from_secs(60);
/// The types [`catalogue_types`] read, by database and catalogue, with the state row's
/// `updated_at` they were read at and when.
type TypesRead = (DateTime<Utc>, std::time::Instant, Option<Vec<String>>);
static CATALOGUE_TYPES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(String, String), TypesRead>>,
> = std::sync::LazyLock::new(Default::default);
/// [`catalogue_types`] read from the type index.
async fn probe_catalogue_types(
    pool: &PgPool,
    catalogues: &[String],
    deadline: Option<std::time::Instant>,
) -> Result<Vec<Option<Vec<String>>>, ApiError> {
    let found: Vec<(i32, String)> = read_cards(pool, Plan::Ordered, deadline, |sql| {
        sql.push("WITH RECURSIVE ");
        for (i, catalogue) in catalogues.iter().enumerate() {
            if i > 0 {
                sql.push(",");
            }
            sql.push(format!("t{i}(type) AS ((SELECT c.type FROM catalogue_card c WHERE c.catalogue="))
                .push_bind(catalogue.clone())
                .push(" ORDER BY c.type LIMIT 1) UNION ALL SELECT (SELECT c.type FROM catalogue_card c WHERE c.catalogue=")
                .push_bind(catalogue.clone())
                .push(format!(" AND c.type>t{i}.type ORDER BY c.type LIMIT 1) FROM t{i} WHERE t{i}.type IS NOT NULL)"));
        }
        for i in 0..catalogues.len() {
            sql.push(if i > 0 { " UNION ALL " } else { " " })
                .push(format!("(SELECT {i}::int4,type FROM t{i} WHERE type IS NOT NULL LIMIT "))
                .push_bind(CATALOGUE_TYPES_MAX + 1)
                .push(")");
        }
    })
    .await?;
    let mut types: Vec<Vec<String>> = vec![vec![]; catalogues.len()];
    for (i, t) in found {
        if let Some(list) = types.get_mut(i as usize) {
            list.push(t);
        }
    }
    Ok(types
        .into_iter()
        .map(|list| (list.len() as i64 <= CATALOGUE_TYPES_MAX).then_some(list))
        .collect())
}
/// The stored cards by type of `catalogues` together, of the types `type` and `exclude_type`
/// leave, as the daemon last counted them (`catalogue::counts`: no request counts them), when
/// they are more than `text_candidates`. `None` when they are no more, so that the search lists
/// every matching card, or while a catalogue has no finished counts: `facet=type` then counts the
/// cards the search lists.
fn full_catalogue_type_counts(
    stored: &crate::catalogue::counts::TypeCounts,
    q: &SearchQuery,
    catalogues: &[String],
    text_candidates: usize,
) -> Result<Option<std::collections::BTreeMap<String, i64>>, ApiError> {
    let types = |name: &'static str, asked: Option<&str>, most| {
        asked
            .map(|t| {
                search_types(name, t, most).map(|t| {
                    model::subtypes(&t)
                        .into_iter()
                        .collect::<std::collections::HashSet<String>>()
                })
            })
            .transpose()
    };
    let wanted = types("type", q.type_name.as_deref(), SEARCH_TYPES_MAX)?;
    let unwanted = types(
        "exclude_type",
        q.exclude_type.as_deref(),
        SEARCH_EXCLUDED_TYPES_MAX,
    )?;
    let Some(finished) = stored.finished(catalogues) else {
        return Ok(None);
    };
    let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for (type_name, count) in finished.iter().flat_map(|c| c.iter()) {
        if wanted.as_ref().is_none_or(|w| w.contains(type_name))
            && !unwanted.as_ref().is_some_and(|u| u.contains(type_name))
        {
            *counts.entry(type_name.clone()).or_insert(0) += count;
        }
    }
    let total: i64 = counts.values().sum();
    Ok((total > text_candidates as i64).then_some(counts))
}
/// `AND` the circle (latitude, longitude, radius in metres) holds `c.point`.
fn push_circle(sql: &mut QueryBuilder<'_, Postgres>, (lat, lon, radius): (f64, f64, f64)) {
    sql.push(" AND ST_DWithin(c.point::geography,ST_SetSRID(ST_MakePoint(")
        .push_bind(lon)
        .push(",")
        .push_bind(lat)
        .push("),4326)::geography,")
        .push_bind(radius)
        .push(")");
}
/// `AND` any of the boxes (west, south, east, north) holds `c.point`.
fn push_boxes(sql: &mut QueryBuilder<'_, Postgres>, boxes: &[[f64; 4]]) {
    sql.push(" AND (");
    for (i, b) in boxes.iter().enumerate() {
        if i > 0 {
            sql.push(" OR ");
        }
        sql.push("c.point && ST_MakeEnvelope(");
        for (j, n) in b.iter().enumerate() {
            if j > 0 {
                sql.push(",");
            }
            sql.push_bind(*n);
        }
        sql.push(",4326)");
    }
    sql.push(")");
}
/// `card_unit`: the catalogue cards `units` as rows of `search_unit`'s columns, with their
/// `labels` and `fame` (a referenced unit has `'{}'` and NULL), of a catalogue that is on. Its
/// document is what a card reads: type, name, description, link, place, its source, for
/// OpenStreetMap, the ODbL attribution, and for MusicBrainz the card it is built from and its
/// labels, which a card credits (`labels_credit`).
fn push_card_units(
    sql: &mut QueryBuilder<'_, Postgres>,
    units: &[CardUnit],
    catalogues: &[String],
) {
    let template = serde_json::to_value(ResourceMeta {
        status: model::Status::Ok,
        ..Default::default()
    })
    .expect("a document");
    sql.push("card_unit AS (SELECT x.unit_id AS id,c.uri,x.host,c.type,string_to_array(x.path,',') AS type_path,c.name,NULL::text AS category,c.point,NULL::timestamptz AS start_at,NULL::timestamptz AS end_at,NULL::text AS venue_id,")
        .push_bind(template)
        .push("::jsonb||jsonb_build_object('type',c.type,'type_path',to_jsonb(string_to_array(x.path,',')),'name',c.name,'description',c.description,'url',c.uri,'source',c.source,'status','ok')||CASE WHEN c.catalogue='musicbrainz' THEN jsonb_build_object('catalogue',jsonb_build_object('catalogue',c.catalogue,'source_id',c.source_id,'hash',encode(substring(c.content_hash from 1 for 16),'hex')),'labels',to_jsonb(c.labels)) ELSE '{}'::jsonb END||CASE WHEN x.page IS NULL THEN '{}'::jsonb ELSE jsonb_build_object('aliases',jsonb_build_array(x.page),'open_in',jsonb_build_array(jsonb_build_object('client',x.host,'url',x.page))) END||CASE WHEN c.point IS NULL THEN '{}'::jsonb ELSE jsonb_build_object('location',jsonb_build_object('lat',ST_Y(c.point),'lon',ST_X(c.point))) END||CASE WHEN c.catalogue='osm' THEN jsonb_build_object('attribution','© OpenStreetMap contributors (ODbL)') WHEN c.catalogue='openfoodfacts' THEN jsonb_build_object('attribution','© Open Food Facts contributors, ODbL 1.0') ELSE '{}'::jsonb END AS doc,to_tsvector('simple',c.name||' '||coalesce(c.description,'')) AS search_text,NULL::text AS resolver,c.updated_at AS resolved_at,NULL::timestamptz AS refresh_at,'ok'::text AS status,NULL::text AS osm_type,NULL::bigint AS osm_id,x.unit_id,NULL::jsonb AS occurrence,c.labels,c.fame,string_to_array(x.hidden,',') AS hidden_by FROM unnest(")
        .push_bind(units.iter().map(|u| u.card).collect::<Vec<_>>())
        .push("::bigint[],")
        .push_bind(units.iter().map(|u| u.unit_id.clone()).collect::<Vec<_>>())
        .push("::text[],")
        .push_bind(units.iter().map(|u| u.type_path.clone()).collect::<Vec<_>>())
        .push("::text[],")
        .push_bind(units.iter().map(|u| u.host.clone()).collect::<Vec<_>>())
        .push("::text[],")
        .push_bind(units.iter().map(|u| u.page.clone()).collect::<Vec<_>>())
        .push("::text[],")
        .push_bind(
            units
                .iter()
                .map(|u| (!u.hidden_by.is_empty()).then(|| u.hidden_by.join(",")))
                .collect::<Vec<_>>(),
        )
        .push("::text[]) AS x(card,unit_id,path,host,page,hidden) JOIN catalogue_card c ON c.id=x.card WHERE c.catalogue=ANY(")
        .push_bind(catalogues.to_vec())
        .push(")), ");
}
/// The rows of `set` but the catalogue cards one of whose `hidden_by` units is in `present` (the
/// rows that passed every filter): the units that stand for them are listed instead. The units
/// named by any card are read once, then each card checked against those present.
fn not_hidden(set: &str, present: &str) -> String {
    format!(
        "SELECT * FROM {set} x WHERE x.hidden_by IS NULL OR NOT x.hidden_by && ARRAY(SELECT h.unit FROM (SELECT DISTINCT unnest(y.hidden_by) AS unit FROM {set} y WHERE y.hidden_by IS NOT NULL) h WHERE h.unit IN (SELECT z.unit_id FROM {present} z))"
    )
}
/// `read`, within a held text-search turn's budget (`deadline`; none: as it is): `None` when the
/// budget ran out first (counted as `budget`). Every read a search makes while it holds a turn
/// goes through here and runs under a `statement_timeout` of what is left ([`begin_read`]), so
/// the turn is held no longer and the statement does not run on after the search answered.
async fn within_turn<T>(
    deadline: Option<std::time::Instant>,
    read: impl std::future::Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(deadline) => match tokio::time::timeout_at(deadline.into(), read).await {
            Ok(done) => Some(done),
            Err(_) => {
                crate::telemetry::search_index_busy("budget");
                None
            }
        },
        None => Some(read.await),
    }
}
/// One of `turns` for `client`, waited for until the search's waits for its turns end
/// (`until`, set at its first wait to `wait` from then).
async fn take_turn(
    turns: &Arc<crate::search_index::Turns>,
    client: Option<std::net::IpAddr>,
    until: &mut Option<tokio::time::Instant>,
    wait: Duration,
) -> Result<crate::search_index::Turn, &'static str> {
    let deadline = *until.get_or_insert_with(|| tokio::time::Instant::now() + wait);
    turns.take(client, deadline).await
}
/// The entries of a batch lookup (`POST /v1/resources/lookup`, `/v1/changes/lookup`,
/// `/v1/occurrences/lookup`), or the occurrences a page may hold (`limit`), that cost one unit of
/// the per-client budget ([`lookup_cost`]).
pub const LOOKUP_ENTRIES_PER_UNIT: usize = 50;
/// The first entries of a resource lookup whose overdue resources move to the front of the
/// refresh queue; the entries past them keep their place.
pub const LOOKUP_EXPEDITED: usize = 50;
/// The budget units of a batch lookup of `entries`: one for each started
/// [`LOOKUP_ENTRIES_PER_UNIT`] (a 500-entry lookup costs 10).
pub(crate) fn lookup_cost(entries: usize) -> usize {
    entries.div_ceil(LOOKUP_ENTRIES_PER_UNIT).max(1)
}
/// A batch lookup's turn, or an occurrences page's, held while it reads: one of
/// `limits.search_plain_reads`, the turns of the searches Postgres reads whole, so lookups and
/// those searches together never hold the whole API pool; waited for at most
/// `limits.search_heavy_wait_ms`, one client address taking at most half of them while others
/// wait. With it, the units of [`lookup_cost`] past the one the budget
/// layer took are charged to `client`. No turn in time: 503 with `Retry-After: 1`, nothing more
/// charged; over the budget: 429 (the answer boxed: a response is large for an `Err`).
pub(crate) async fn lookup_turn(
    state: &AppState,
    client: Option<std::net::IpAddr>,
    entries: usize,
) -> Result<crate::search_index::Turn, Box<Response>> {
    let deadline =
        tokio::time::Instant::now() + Duration::from_millis(state.config.search.heavy_wait_ms);
    let turn = state
        .plain_reads
        .take(client, deadline)
        .await
        .map_err(|reason| {
            crate::telemetry::lookup_busy(reason);
            Box::new(busy_search(LOOKUP_BUSY))
        })?;
    let rest = lookup_cost(entries) - 1;
    if let Some(client) = client.filter(|_| rest > 0) {
        state
            .charge(client, rest)
            .await
            .map_err(|refused| Box::new(refused.into_response()))?;
    }
    Ok(turn)
}
/// The message of a batch lookup's 503 for want of a turn.
const LOOKUP_BUSY: &str = "lookup is busy, try again shortly";
/// The 503 of a search with no free turn (a heavy search's, a plain read's): asked again a second
/// later, one is likely free. It read nothing ([`not_run`]).
fn search_busy() -> Response {
    not_run(busy_search(SEARCH_BUSY))
}
/// The message of a search's 503 for want of a turn.
const SEARCH_BUSY: &str = "search is busy, try again shortly";
/// The 503 of a search whose read ran past the pool's statement timeout ([`search_timed_out`]):
/// asked again as it is, it likely runs as long. It read, so its units stay spent.
fn search_ran_past() -> Response {
    busy_search(SEARCH_RAN_PAST)
}
/// The message of [`search_ran_past`]'s 503.
pub(crate) const SEARCH_RAN_PAST: &str =
    "search ran past its time: narrow the search, or try again shortly";
/// A search's 503 with `message` and `Retry-After: 1`.
fn busy_search(message: &str) -> Response {
    let mut response = ApiError(StatusCode::SERVICE_UNAVAILABLE, message.into()).into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
    response
}
/// `response`, marked for the budget layer as a search or a map count that read nothing for want
/// of a turn (`public_budget` gives its heavy units back, a map count's reach units).
fn not_run(mut response: Response) -> Response {
    response.extensions_mut().insert(NotRun);
    response
}
/// On a response: a search that found no turn (heavy, or of the text searches) and read
/// nothing past its reach and boost sets, or a map count that found no turn and read nothing
/// ([`not_run`]).
#[derive(Clone, Copy)]
struct NotRun;
/// The answer to a text search the text index could not serve in time: `503` with
/// `Retry-After: 1` (a turn is likely free a second later).
fn text_search_busy() -> Response {
    let mut response = ApiError(
        StatusCode::SERVICE_UNAVAILABLE,
        "text search is busy, try again shortly".into(),
    )
    .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("1"));
    response
}
/// How many times `limits.search_text_candidates` a trending text search reads from the index.
pub const TRENDING_CANDIDATES: usize = 20;
/// The most candidates a trending text search reads, whatever the limit.
pub const TRENDING_MOST: usize = 10_000;
/// The text of `q`, when there is one to match (an empty `q` filters nothing).
fn query_text(q: &SearchQuery) -> Option<&str> {
    q.q.as_deref().filter(|s| !s.is_empty())
}
/// The ranking a search uses: its `sort`, else `relevance` for a text search (`related` ranks
/// its own rows), else the activity score (`None`).
fn effective_sort(q: &SearchQuery) -> Option<&str> {
    match q.sort.as_deref() {
        Some(sort) => Some(sort),
        None if q.related.is_none() && query_text(q).is_some() => Some("relevance"),
        None => None,
    }
}
/// How much a name match weighs in [`relevance`]: more than the best tag and description
/// matches together (2·[`TAG_WEIGHT`] + 2), so the name always comes first.
pub const NAME_WEIGHT: f64 = 9.0;
/// How much a tag-label match weighs: more than the best description match (2).
pub const TAG_WEIGHT: f64 = 3.0;
/// The labels a tag must equal to match `text` exactly: its words lowercased, joined by a
/// space, a hyphen, an underscore or nothing (`daft punk`, `daft-punk`, `daft_punk`, `daftpunk`).
fn label_spellings(text: &str) -> Vec<String> {
    let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    let mut spellings: Vec<String> = [" ", "-", "_", ""]
        .iter()
        .map(|joint| words.join(joint))
        .collect();
    spellings.dedup();
    spellings
}
/// The longest `q`, in characters (its words and the single spaces between them), that matches
/// a name only at the start of a word: `lol` finds `LOLcats` but not `jimloli`, `ai` finds `AI`
/// and `Airbnb` but not `Rain`, `lnd` finds `lightningnetwork/lnd`. Longer text also matches
/// inside a name and by the trigram fallback (`musical` for `music`). Whole words (name or
/// description) match at any length.
pub const SHORT_QUERY_CHARS: usize = 3;
/// How a short `q` ([`SHORT_QUERY_CHARS`]) of letters and digits matches a name: each word
/// somewhere in it (`ILIKE`, which the name's trigram index serves for a word of three letters)
/// and the words, in order and apart only by white space, where a word starts: the lowered name
/// (lowered as `ILIKE` lowers it) matches [`word_start_regex`] followed by `words` lowered the
/// same way.
struct WordStart {
    patterns: Vec<String>,
    words: String,
}
/// Where a word starts, for [`WordStart`]: the start of the name or a character that is neither
/// a letter, a digit nor a combining mark ([`word_char`]: white space, punctuation, symbols such
/// as `™` or `・`, emoji), so `/`, `.` and `-` start words (`lightningnetwork/lnd`). The letters
/// and digits are Rust's Unicode tables, the same as [`word_start`]'s own test, listed by code
/// point (never through the database's locale: `[[:alnum:]]` under the C locale would take `É`
/// for a separator). Built once.
fn word_start_regex() -> &'static str {
    static REGEX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    REGEX.get_or_init(|| {
        let escape = |c: char| match u32::from(c) {
            n @ 0..=0xFFFF => format!("\\u{n:04x}"),
            n => format!("\\U{n:08x}"),
        };
        let mut class = String::new();
        let mut run: Option<(char, char)> = None;
        let close = |run: (char, char), class: &mut String| {
            class.push_str(&escape(run.0));
            if run.1 != run.0 {
                class.push('-');
                class.push_str(&escape(run.1));
            }
        };
        for c in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            match (word_char(c), run) {
                (true, Some((first, last))) if u32::from(last) + 1 == u32::from(c) => {
                    run = Some((first, c))
                }
                (true, _) => {
                    if let Some(done) = run.replace((c, c)) {
                        close(done, &mut class);
                    }
                }
                (false, _) => {
                    if let Some(done) = run.take() {
                        close(done, &mut class);
                    }
                }
            }
        }
        if let Some(done) = run {
            close(done, &mut class);
        }
        format!("(^|[^{class}])")
    })
}
/// The [`WordStart`] match of `text`. `None` for longer text, for text with other signs (`c++`
/// and `c#` stay as precise as a match inside the name), for a script written without spaces
/// between words (Chinese, Japanese, Thai, ...), where only a match inside a run finds a word,
/// and for Hebrew and Arabic, which write prefixes onto words ([`prefixing_script`]).
fn word_start(text: &str) -> Option<WordStart> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let chars =
        words.iter().map(|w| w.chars().count()).sum::<usize>() + words.len().saturating_sub(1);
    let plain = |c: char| c.is_alphanumeric() && !unspaced_script(c) && !prefixing_script(c);
    if words.is_empty() || chars > SHORT_QUERY_CHARS || !words.iter().all(|w| w.chars().all(plain))
    {
        return None;
    }
    // Letters and digits only: nothing to escape in either pattern.
    Some(WordStart {
        patterns: words.iter().map(|w| format!("%{w}%")).collect(),
        words: words.join("\\s+"),
    })
}
/// `r` matches `text` (Postgres' text search): its words in the name or description
/// (`websearch_to_tsquery`), or for a short text a name word that starts so ([`word_start`]),
/// else the text inside the name (`ILIKE`) or a name similar to it (`pg_trgm`'s `%`).
fn push_text_match(sql: &mut QueryBuilder<'_, Postgres>, text: &str) {
    sql.push("(r.search_text @@ websearch_to_tsquery('simple',")
        .push_bind(text.to_owned())
        .push(") OR ");
    match word_start(text) {
        Some(starts) => push_word_start(sql, starts),
        None => {
            sql.push("r.name ILIKE ")
                .push_bind(like_anywhere(text))
                .push(" OR r.name % ")
                .push_bind(text.to_owned());
        }
    }
    sql.push(")");
}
/// `r.name` matches the short text ([`WordStart`]).
fn push_word_start(sql: &mut QueryBuilder<'_, Postgres>, starts: WordStart) {
    sql.push("(");
    for pattern in starts.patterns {
        sql.push("r.name ILIKE ").push_bind(pattern).push(" AND ");
    }
    sql.push("lower(r.name) ~ (")
        .push_bind(word_start_regex())
        .push("||lower(")
        .push_bind(starts.words)
        .push(")))");
}
/// A letter of a script that writes articles and short words onto the next word (Hebrew `ה`,
/// `ו`; Arabic `ال`), so a short `q` in it keeps the match inside the name: `فن` finds `الفن`.
fn prefixing_script(c: char) -> bool {
    matches!(
        u32::from(c),
        0x0590..=0x08FF // Hebrew, Arabic, Syriac, Thaana, NKo, Samaritan, Mandaic, Arabic extended
            | 0xFB1D..=0xFDFF // Hebrew and Arabic presentation forms A
            | 0xFE70..=0xFEFF // Arabic presentation forms B
    )
}
/// `text` anywhere, as an `ILIKE` pattern.
fn like_anywhere(text: &str) -> String {
    format!(
        "%{}%",
        text.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}
/// `sort=relevance`: how well `text` matches a row, in whole points, so the activity score
/// (squashed below 1 by the caller) only breaks ties. Lexicographic: the name's match
/// (exact 4, the whole phrase as words 3, every word 2, a partial or fuzzy match 1, for a short
/// `q` only word starts: [`word_start`]) times
/// [`NAME_WEIGHT`], then a tag label (equal 2, holding the phrase as words 1) times
/// [`TAG_WEIGHT`], then the text (the phrase as words in the description 2, every word in the
/// name and description together 1). Tags count as the filters do: the row's references and its
/// aliases' (posts' own rows left out), in the author/reach scope. They are read by resource
/// through the reference index.
fn relevance(
    sql: &mut QueryBuilder<'_, Postgres>,
    q: &SearchQuery,
    reach: &Option<crate::nexus::ReachSet>,
    text: &str,
) {
    let exact = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    // The name's words, read once per row.
    sql.push(
        "(SELECT ((CASE WHEN lower(btrim(regexp_replace(coalesce(r.name,''),'\\s+',' ','g')))=",
    )
    .push_bind(exact)
    .push(" THEN 4 WHEN v.name @@ phraseto_tsquery('simple',")
    .push_bind(text.to_owned())
    .push(") THEN 3 WHEN v.name @@ websearch_to_tsquery('simple',")
    .push_bind(text.to_owned())
    .push(") THEN 2 WHEN ");
    match word_start(text) {
        Some(starts) => push_word_start(sql, starts),
        None => {
            sql.push("r.name ILIKE ")
                .push_bind(like_anywhere(text))
                .push(" OR r.name % ")
                .push_bind(text.to_owned());
        }
    }
    sql.push(format!(" THEN 1 ELSE 0 END)*{NAME_WEIGHT:.1}+coalesce((SELECT max(CASE WHEN f.label=ANY("))
        .push_bind(label_spellings(text))
        .push(") THEN 2 WHEN to_tsvector('simple',f.label) @@ phraseto_tsquery('simple',")
        .push_bind(text.to_owned())
        .push(") THEN 1 ELSE 0 END) FROM reference f WHERE f.resource_id IN (SELECT r.id UNION ALL SELECT a.alias_id FROM resource_alias a WHERE a.root_id=r.id) AND f.kind<>'post' AND f.label IS NOT NULL");
    scope(sql, q, reach);
    sql.push(format!(
        "),0)*{TAG_WEIGHT:.1}+(CASE WHEN to_tsvector('simple',coalesce(r.doc->>'description','')) @@ phraseto_tsquery('simple',"
    ))
    .push_bind(text.to_owned())
    .push(") THEN 2 WHEN r.search_text @@ websearch_to_tsquery('simple',")
    .push_bind(text.to_owned())
    .push(") THEN 1 ELSE 0 END)) FROM (SELECT to_tsvector('simple',coalesce(r.name,'')) AS name) v)::double precision");
}
/// The trending window: `{n}h` or `{n}d` between one hour and 90 days, default seven days.
pub(crate) fn trend_window(window: Option<&str>) -> Result<chrono::Duration, ApiError> {
    let Some(window) = window else {
        return Ok(chrono::Duration::days(7));
    };
    let bad = || ApiError::bad("window is {n}h or {n}d, from 1h to 90d");
    // The unit by suffix, never by byte index: the value may end in any character.
    let (number, hours) = match (window.strip_suffix('h'), window.strip_suffix('d')) {
        (Some(number), _) => (number, true),
        (_, Some(number)) => (number, false),
        _ => return Err(bad()),
    };
    if number.is_empty() || number.len() > 4 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: i64 = number.parse().map_err(|_| bad())?;
    let span = if hours {
        chrono::Duration::hours(n)
    } else {
        chrono::Duration::days(n)
    };
    if span < chrono::Duration::hours(1) || span > chrono::Duration::days(90) {
        return Err(bad());
    }
    Ok(span)
}
/// What `key` matches: resources with one of these join keys (their own, or one an exact lookup
/// named them by), or with this fact.
#[derive(Debug, PartialEq)]
pub(crate) struct KeyFilter {
    keys: Vec<String>,
    /// Facts of these names with this value.
    fact: Option<(Vec<&'static str>, String)>,
}
pub(crate) fn key_filter(key: &str) -> Result<KeyFilter, ApiError> {
    let bad = || {
        ApiError::bad("key is mbid:{uuid}, wikidata:{Q-id}, isrc:{ISRC}, upc:{UPC, EAN or GTIN with its check digit}, gtin:{a product's barcode}, isbn:{ISBN-10 or ISBN-13}, imdb:{tt and 7–8 digits}, podcast:{GUID}, osm:{type}/{id}, doi:{DOI}, any key as a resource read lists it (keys), or another namespace a source records (docs/sources)")
    };
    let (kind, value) = key.split_once(':').ok_or_else(bad)?;
    let keys = |keys: Vec<String>| KeyFilter { keys, fact: None };
    // ISRCs and barcodes are keys and facts alike.
    let both = |name: &'static str, value: String| KeyFilter {
        keys: vec![format!("{name}:{value}")],
        fact: Some((vec![name], value)),
    };
    match kind {
        "mbid" => {
            let id = crate::hubs::mbid(value).ok_or_else(bad)?;
            // A merged MusicBrainz page keeps the MBID it was merged from as `mbid_was`, a music
            // video keyed by its song its own MBID as `video_mbid`.
            Ok(KeyFilter {
                keys: [
                    crate::hubs::MbKind::Recording,
                    crate::hubs::MbKind::Release,
                    crate::hubs::MbKind::ReleaseGroup,
                    crate::hubs::MbKind::Artist,
                ]
                .into_iter()
                .filter_map(|k| crate::hubs::key::mb(k, &id))
                .collect(),
                fact: Some((vec!["mbid_was", "video_mbid"], id)),
            })
        }
        "wikidata" => Ok(keys(vec![
            crate::hubs::key::wikidata(value).ok_or_else(bad)?
        ])),
        "isrc" => Ok(both("isrc", crate::music::isrc(value).ok_or_else(bad)?)),
        "upc" => Ok(both("upc", crate::barcode::gtin13(value).ok_or_else(bad)?)),
        // A product's barcode (`kinds::products`).
        "gtin" => Ok(both("gtin", crate::barcode::gtin13(value).ok_or_else(bad)?)),
        // The books source records each edition's ISBN-13s as facts.
        "isbn" => crate::links::isbn(key)
            .map(|n| both("isbn", crate::links::isbn13(&n)))
            .ok_or_else(bad),
        "imdb" if crate::also_on::media::imdb(value) => Ok(keys(vec![format!("imdb:{value}")])),
        // A MusicBrainz key as stored: `mb:{recording|release|release-group|artist}:{mbid}`.
        "mb" => {
            let (kind, id) = value.split_once(':').ok_or_else(bad)?;
            let kind = crate::hubs::MbKind::parse(kind).ok_or_else(bad)?;
            Ok(keys(vec![crate::hubs::key::mb(kind, id).ok_or_else(bad)?]))
        }
        // A show's GUID, or a podcast key as stored: `podcast:guid:…`, `podcast:apple:…`,
        // `podcast:apple_episode:…`, `podcast:item:{show GUID}:{SHA-256 of the item GUID}`,
        // `podcast:enclosure:{SHA-256 of the URL}` (or the enclosure's URL itself).
        "podcast" => {
            let guid = crate::also_on::media::guid;
            let key = match value.split_once(':') {
                Some(("guid", g)) => guid(g).map(|g| format!("podcast:guid:{g}")),
                Some((kind @ ("apple" | "apple_episode"), id)) if crate::lookups::digits(id) => {
                    Some(format!("podcast:{kind}:{id}"))
                }
                Some(("enclosure", file)) => {
                    let hash = file.to_ascii_lowercase();
                    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                        Some(format!("podcast:enclosure:{hash}"))
                    } else {
                        crate::also_on::media::enclosure_key(file)
                    }
                }
                Some(("item", rest)) => rest.split_once(':').and_then(|(g, hash)| {
                    let hash = hash.to_ascii_lowercase();
                    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| Some(format!("podcast:item:{}:{hash}", guid(g)?)))
                        .flatten()
                }),
                _ => guid(value).map(|g| format!("podcast:guid:{g}")),
            };
            key.map(|k| keys(vec![k])).ok_or_else(bad)
        }
        // The lookups' keys: places, papers, packages, repositories, games, documents.
        _ => crate::lookups::search_key(kind, value)
            .map(|key| keys(vec![key]))
            .ok_or_else(bad),
    }
}
/// How much the `boost` set weighs against a card's own score: `BOOST_WEIGHT · log1p(n)` for
/// `n` authors in the set who referenced it (with the same 30-day half-life), so one recent
/// reference from the set counts as much as about three taggers do in the score.
pub const BOOST_WEIGHT: f64 = 2.0;
/// After this many 30-day halvings (about five years) a boost counts nothing.
pub const BOOST_HALF_LIVES: i64 = 60;
/// The columns of `search_unit` (and `resource_unit`), in order.
pub const UNIT_COLUMNS: &str = "id,uri,host,type,type_path,name,category,point,start_at,end_at,venue_id,doc,search_text,resolver,resolved_at,refresh_at,status,osm_type,osm_id,unit_id,occurrence";
/// A related row's rank from `{counts}.n` and `.at`: its shared taggers, then the newest of
/// their references, in whole seconds after the window's start `since`. Every counted reference
/// is in the window (at most 3,650 days, under 1e10 seconds), so the second term never reaches
/// the first, whatever the dates; exact in a double up to 900,000 taggers.
fn related_rank(sql: &mut QueryBuilder<'_, Postgres>, counts: &str, since: DateTime<Utc>) {
    sql.push(format!(
        "({counts}.n*1e10+floor(extract(epoch FROM {counts}.at-"
    ))
    .push_bind(since)
    .push(")))::double precision");
}

/// A related row's `because` from what its rank counted: `shared`, the count (`n`), and of its
/// taggers (`authors`, space-separated keys, repeats allowed) the [`BECAUSE_TAGGERS`] who tagged
/// the resource most recently, read from the bounded sample (`related_taggers`), never from the
/// reference table. Built in the final projection, for the page's rows alone; the rows before it
/// carry `n` and `authors` as `because_n` and `because_authors`, which the item drops.
fn related_because(sql: &mut QueryBuilder<'_, Postgres>, item: &str, n: &str, authors: &str) {
    sql.push(format!(
        "(({item})-'because_n'-'because_authors')||jsonb_build_object('because',jsonb_build_object('shared',{n},'taggers',to_jsonb(ARRAY(SELECT t.author FROM related_taggers t WHERE t.author IN (SELECT unnest(string_to_array({authors},' '))) ORDER BY t.at DESC,t.author LIMIT {BECAUSE_TAGGERS}))))"
    ));
}
/// The version of a search page's shape, in its ETag: a page cached under another version is
/// never answered 304. Move it when a search row gains or loses a field, a field reads otherwise
/// for stored rows, or the same query finds other rows or the same rows in another order.
/// 14: `site` and the host facet's `site` name the source, else the page, else the bare host.
/// 15: a site name in its own letter case that spells its host (`Crypto.com`) is a name again.
/// 16: a MusicBrainz catalogue card's `labels` (its genres there) carry their credit.
/// 17: `sort=recent` lists unreferenced catalogue cards after referenced units.
/// 18: unfiltered `q=""` `facets.type` returns full stored catalogue counts merged with referenced links.
/// 19: a catalogue card's image and links from other catalogues and open databases.
/// 20: a link somebody only previewed is no other card's `also_on`, `maybe_same` or group member.
pub const SEARCH_SHAPE: u32 = 20;
/// The most taggers a related row's `because` names.
pub const BECAUSE_TAGGERS: usize = 3;

fn scope(
    sql: &mut QueryBuilder<'_, Postgres>,
    q: &SearchQuery,
    reach: &Option<crate::nexus::ReachSet>,
) {
    if let Some(author) = &q.author {
        sql.push(" AND f.author=").push_bind(author.clone());
    }
    if let Some(reach) = reach {
        sql.push(" AND f.author=ANY(")
            .push_bind(reach.authors.clone())
            .push(")");
    }
}
/// What a search page's ETag hashes besides its query, read in the page's own snapshot: the
/// Nexus feed cursors and the search revision (`search_write`), which every write that can change
/// a page moves, the hint passes' pairs included (`store::note_search_write`). A page that has not
/// seen a change never carries the revision that includes it.
pub const REVISION: &str = "jsonb_build_array((SELECT jsonb_agg(jsonb_build_array(cursor,epoch) ORDER BY nexus) FROM feed_cursor),(SELECT revision FROM search_revision WHERE id=1))";

/// The orders a page can read from a prefix of `resource_score` ([`rank_prefix`]).
#[derive(Clone, Copy)]
enum PrefixOrder {
    /// The activity score, halved every 30 days since its update.
    Activity,
    /// The newest reference.
    Recent,
}
/// `resource_score_rank_idx`'s order: the activity rank's base-2 logarithm, read at no instant.
/// At any instant it orders scores as the decayed score does
/// (`score · 2^(-(at - updated_at)/30 d)` = `2^(key - at/30 d)`), for scores updated before it.
const RANK_KEY: &str = "(ln(score)/ln(2.0::float8)+extract(epoch FROM (updated_at-'1970-01-01 00:00:00+00'::timestamptz))/2592000.0)";
/// Whether `q` asks for every unit in its order: no text, filter, related seed, boost or
/// grouping. A page ranked alone that does not reads a larger prefix after its first missed
/// ([`prefix_order`]). `closed` and `referenced` let
/// in more rows or leave out only catalogue cards, which no prefix holds; `viewer`, `match`
/// and `window` act only with a filter or an order that has none. Every field is named, so a
/// new one is decided here.
fn lists_everything(q: &SearchQuery) -> bool {
    let SearchQuery {
        q: text,
        type_name,
        exclude_type,
        category,
        host,
        key,
        related,
        tags,
        match_mode: _,
        author,
        reach,
        boost,
        viewer: _,
        sort: _,
        window: _,
        limit: _,
        cursor: _,
        facet: _,
        bbox,
        near,
        radius,
        from,
        to,
        venue,
        in_collection,
        remote,
        closed: _,
        ingredient,
        collapse,
        referenced: _,
    } = q;
    [
        text,
        type_name,
        exclude_type,
        category,
        host,
        key,
        related,
        tags,
        author,
        reach,
        boost,
        bbox,
        near,
        radius,
        from,
        to,
        venue,
        in_collection,
        ingredient,
        collapse,
    ]
    .iter()
    .all(|f| f.as_deref().is_none_or(str::is_empty))
        && remote.is_none()
}
/// The resources best ranked for a page, and the rank no resource left out reaches.
struct RankPrefix {
    ids: Vec<String>,
    /// Every resource left out ranks below this.
    bound: f64,
    /// It holds every score below the cursor: a larger prefix would hold the same.
    whole: bool,
}
impl RankPrefix {
    /// Whether the page read from the prefix is the page: a row past the page (there are more)
    /// that outranks every resource left out, so no left-out row belongs before it.
    fn holds(&self, row: &sqlx::postgres::PgRow, limit: usize) -> Result<bool, ApiError> {
        let items: Vec<Value> = serde_json::from_value(row.try_get("items")?)?;
        Ok(items.len() > limit
            && items[limit]["rank"]
                .as_f64()
                .is_some_and(|rank| rank > self.bound + self.bound.abs() * 1e-9))
    }
    /// Whether a prefix `ratio` times this one's size could hold the page: its referenced rows
    /// (the matches among this prefix's resources; a catalogue card, `fame` set, is in no
    /// prefix), as many again in each further share of the larger prefix, are a page and the row
    /// past it.
    fn could_fill(
        &self,
        row: &sqlx::postgres::PgRow,
        limit: usize,
        ratio: f64,
    ) -> Result<bool, ApiError> {
        let items: Vec<Value> = serde_json::from_value(row.try_get("items")?)?;
        let referenced = items.iter().filter(|item| item["fame"].is_null()).count();
        Ok(referenced as f64 * ratio >= (limit + 1) as f64)
    }
}
/// How long one read of `resource_score`'s row estimate stands for every search.
const SCORED_FOR: Duration = Duration::from_secs(60);
/// Whether `resource_score` holds about `most` rows or more: Postgres' row estimate (`reltuples`,
/// kept by its statistics; none taken yet counts as none), read at most once a minute for every
/// search. A failed read keeps the last estimate read for another minute; with none read yet it
/// counts as none and the search reads as in a small catalogue: the estimate never fails a
/// search.
async fn scored_at_least(state: &AppState, most: u64) -> bool {
    if most == 0 {
        return true;
    }
    let kept = *state.scored.lock().expect("scored estimate");
    let estimate = match kept {
        Some((read_at, estimate)) if read_at.elapsed() < SCORED_FOR => estimate,
        _ => match sqlx::query_scalar::<_, f64>(
            "SELECT coalesce((SELECT reltuples::float8 FROM pg_class WHERE oid='resource_score'::regclass),0)",
        )
        .fetch_one(&state.pool)
        .await
        {
            Ok(estimate) => {
                *state.scored.lock().expect("scored estimate") =
                    Some((std::time::Instant::now(), estimate));
                estimate
            }
            Err(error) => {
                tracing::warn!(error = %crate::resolver::log_error(&error), "resource_score's row estimate unread; the last one read stands, if any");
                // The last estimate read by any search (one may have read it meanwhile).
                let mut scored = state.scored.lock().expect("scored estimate");
                match *scored {
                    Some((_, estimate)) => {
                        *scored = Some((std::time::Instant::now(), estimate));
                        estimate
                    }
                    None => 0.0,
                }
            }
        },
    };
    estimate >= most as f64
}
/// The statements of a prefix in `order` ([`rank_prefix`]), each read through its index
/// (`resource_score_rank_idx`, `resource_score_newest_idx`; a test holds them to it): the best
/// ranked at or below a key (`$1`, `$2` of them), those at or below a key and at or above
/// another (`$1`, `$2`, at most `$3`), and the key of the best ranked strictly below a key (`$1`).
fn prefix_statements(order: PrefixOrder) -> [String; 3] {
    // The order's key (as a number), what it reads, and its order. Recent compares the timestamp
    // itself, so its index reads in order.
    let (key, filter, order_by, le, ge, lt) = match order {
        PrefixOrder::Activity => (
            RANK_KEY.to_owned(),
            "score>0",
            RANK_KEY.to_owned(),
            format!("{RANK_KEY}<=$1"),
            format!("{RANK_KEY}>=$2"),
            format!("{RANK_KEY}<$1"),
        ),
        PrefixOrder::Recent => (
            "extract(epoch FROM newest_at)::float8".to_owned(),
            "true",
            "newest_at".to_owned(),
            "newest_at<=to_timestamp($1)".to_owned(),
            "newest_at>=to_timestamp($2)".to_owned(),
            "newest_at<to_timestamp($1)".to_owned(),
        ),
    };
    [
        format!("SELECT resource_id,{key} FROM resource_score WHERE {filter} AND {le} ORDER BY {order_by} DESC LIMIT $2"),
        format!("SELECT resource_id FROM resource_score WHERE {filter} AND {le} AND {ge} LIMIT $3"),
        format!("SELECT {key} FROM resource_score WHERE {filter} AND {lt} ORDER BY {order_by} DESC LIMIT 1"),
    ]
}
/// The `size` resources best ranked in `order` below a page's cursor (its last rank), every
/// resource tied with the last of them, and `late` (the scores updated after the page's instant
/// `at`, which rank as undecayed); `None` when the cursor is past every score, or those with the
/// ties are more than `most` (`limits.search_prefix_rows`, or `limits.search_prefix_filtered_rows`
/// for a filtered page's larger one, and `limits.search_prefix_ties`).
/// Read in the page's own snapshot (`conn`).
async fn rank_prefix(
    conn: &mut sqlx::PgConnection,
    order: PrefixOrder,
    (size, most): (i64, i64),
    at: DateTime<Utc>,
    cursor: Option<f64>,
    late: &[String],
) -> Result<Option<RankPrefix>, sqlx::Error> {
    let at_key = at.timestamp_micros() as f64 / 1e6 / 2_592_000.0;
    // The rank of a resource at a key.
    let rank_at: fn(f64, f64) -> f64 = match order {
        PrefixOrder::Activity => |key, at_key| (key - at_key).exp2(),
        PrefixOrder::Recent => |key, _| key.max(0.0),
    };
    let below = match (order, cursor) {
        (_, None) => f64::INFINITY,
        (PrefixOrder::Activity, Some(rank)) if rank > 0.0 => rank.log2() + at_key + 1e-6,
        (PrefixOrder::Recent, Some(rank)) if rank > 0.0 => rank + 1e-3,
        (_, Some(_)) => return Ok(None),
    };
    let [top, tied, next] = prefix_statements(order);
    let top: Vec<(String, f64)> = sqlx::query_as(&top)
        .bind(below)
        .bind(size)
        .fetch_all(&mut *conn)
        .await?;
    let mut ids: Vec<String> = late.to_vec();
    let Some((_, last)) = top.last().filter(|_| top.len() as i64 == size) else {
        // Every score below the cursor is in: a resource left out has none (rank 0).
        ids.extend(top.into_iter().map(|(id, _)| id));
        return Ok(Some(RankPrefix {
            ids,
            bound: 0.0,
            whole: true,
        }));
    };
    // The last one's ties, so the resources left out rank strictly lower. A newest reference read
    // back as seconds may lose its last microsecond: its edge is taken 10 µs early (more ties in,
    // a bound no lower than the left-out's).
    let last = match order {
        PrefixOrder::Activity => *last,
        PrefixOrder::Recent => *last - 1e-5,
    };
    let tied: Vec<String> = sqlx::query_scalar(&tied)
        .bind(below)
        .bind(last)
        .bind(most + 1)
        .fetch_all(&mut *conn)
        .await?;
    if tied.len() as i64 > most {
        return Ok(None);
    }
    let next: Option<f64> = sqlx::query_scalar(&next)
        .bind(last)
        .fetch_optional(&mut *conn)
        .await?;
    ids.extend(tied);
    Ok(Some(RankPrefix {
        ids,
        bound: next.map_or(0.0, |next| rank_at(next, at_key)),
        whole: next.is_none(),
    }))
}
#[utoipa::path(get,tag="Search",path="/v1/search",params(SearchQuery),responses((status=200,body=SearchResponse,description="A page of cards"),(status=304,description="ETag unchanged"),(status=400,description="Invalid or unavailable filter"),(status=451,description="The item `related` names was taken down on this instance"),(status=501,description="wot_2 asked of an instance whose Nexus serves no reach set"),(status=502,description="Nexus reach unavailable"),(status=429,description="Over the per-client budget: a search costs a unit, and more with `reach`, `boost`, `related`, `facet` or `sort=trending`"),(status=503,description="Search is busy: the text index had no turn for a text search, the search ran past its time (`limits.search_index_budget_ms`), or its client runs its share of turns already; or a facet, trending or related search found none of its turns (`limits.search_heavy_searches`) within `limits.search_heavy_wait_ms`; or a search Postgres reads whole outside a text turn found none of `limits.search_plain_reads` within it, or its read ran past the statement timeout",headers(("Retry-After"=u64,description="Seconds to wait before asking again: 1")))))]
pub async fn search(
    State(state): State<AppState>,
    Query(q): Query<SearchQuery>,
    headers: HeaderMap,
    client: Option<axum::Extension<ClientAddr>>,
) -> Result<Response, ApiError> {
    // A search runs in a task of its own, which holds its turns (the heavy searches', the text
    // index's) until its statements are done: a client that leaves mid-search drops only the
    // wait for the answer, while Postgres still reads on the search's connection.
    use tracing::Instrument;
    match tokio::spawn(search_in_turn(state, q, headers, client).in_current_span()).await {
        // Whichever of its reads it was.
        Ok(Err(error)) if is_search_timed_out(&error) => Ok(search_ran_past()),
        Ok(answer) => answer,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "stopping".into())),
    }
}
/// A search stage's value, or the answer the search gives at once (a busy search's 503).
type Stage<T> = Result<ControlFlow<Response, T>, ApiError>;
/// Each reach set's revision (`reach`, then `boost`): the hash of its authors, and whether Nexus
/// truncated it.
type ReachRevisions = (Option<(String, bool)>, Option<(String, bool)>);
/// What a search's stages before its page read: the request, its filters, its instant, the
/// catalogues that are on and its client.
struct SearchInputs<'a> {
    state: &'a AppState,
    q: &'a SearchQuery,
    tags: &'a Vec<String>,
    spatial: &'a crate::spatial::Filters,
    at: DateTime<Utc>,
    sort: Option<&'a str>,
    catalogues: &'a Vec<String>,
    client: Option<std::net::IpAddr>,
}
/// What a search page's statement and answer are built from: the request and its filters, and
/// what the stages before the page read.
struct SearchPage<'a> {
    config: &'a Config,
    q: &'a SearchQuery,
    tags: &'a Vec<String>,
    key: &'a Option<KeyFilter>,
    spatial: &'a crate::spatial::Filters,
    reach: &'a Option<crate::nexus::ReachSet>,
    boost: &'a Option<crate::nexus::ReachSet>,
    /// The page's instant (the cursor's on a later page).
    at: DateTime<Utc>,
    cursor: &'a Option<PageCursor>,
    sort: Option<&'a str>,
    trending: bool,
    /// The `related` resource's root.
    related: &'a Option<String>,
    /// The start of a related search's window.
    since: Option<DateTime<Utc>>,
    /// The text index's candidates.
    candidates: &'a Option<crate::search_index::Candidates>,
    card_units: &'a CardUnits,
    /// The catalogues that are on.
    catalogues: &'a Vec<String>,
    /// The catalogues whose cards' labels count as tags.
    labelled: &'a Vec<String>,
    /// Catalogue cards are listed beside the referenced units.
    with_cards: bool,
    /// Some resource is built from a catalogue card.
    backed: bool,
    asked: FacetsAsked,
    /// The stored catalogue cards by type when `facet=type` counts them all
    /// ([`full_catalogue_type_counts`]).
    full_type_counts: Option<&'a std::collections::BTreeMap<String, i64>>,
    /// The catalogue is large enough (`limits.search_prefix_filtered_from`) that a bounded page
    /// reads its rows by their resources' IDs ([`bounded_resources`]).
    by_id: bool,
}
/// [`search`] itself, run in its own task.
async fn search_in_turn(
    state: AppState,
    q: SearchQuery,
    headers: HeaderMap,
    client: Option<axum::Extension<ClientAddr>>,
) -> Result<Response, ApiError> {
    let tags = validate_search(&q)?;
    let key = q.key.as_deref().map(key_filter).transpose()?;
    if q.collapse.is_some() && !state.config.groups.enabled {
        return Err(ApiError::bad("groups are disabled"));
    }
    let cursor = q
        .cursor
        .as_deref()
        .map(|s| PageCursor::decode(s, &state.cursor_mac))
        .transpose()?;
    // A later page resolves relative times at the cursor's pinned instant, as page one did.
    let at = cursor.as_ref().map_or_else(|| state.now(), |c| c.at);
    let spatial = crate::spatial::Filters::parse_at(&q, &state.config.search, at)
        .map_err(|e| ApiError::bad(e.to_string()))?;
    if !state.config.nexus_reach_set
        && [&q.reach, &q.boost]
            .iter()
            .any(|set| set.as_deref() == Some("wot_2"))
    {
        return Err(ApiError(
            StatusCode::NOT_IMPLEMENTED,
            "wot_2 is not supported: the Nexus this instance reads serves no reach set".into(),
        ));
    }
    let (reach, boost) = reach_sets(&state, &q).await?;
    let (filter, reach_revision) = search_filter(&q, &reach, &boost)?;
    if let Some(c) = &cursor {
        if c.filter != filter
            || !c.score.is_finite()
            || !model::valid_id(&c.id)
            || c.at > state.now() + chrono::Duration::seconds(5)
        {
            return Err(ApiError::bad("cursor does not match this search"));
        }
    }
    let sort = effective_sort(&q);
    let trending = sort == Some("trending");
    // A heavy search: facets, which count the whole matching set; trending, which counts every
    // reference in its window; related. It takes one of `limits.search_heavy_searches` turns for
    // the rest of the request, so such searches never hold the whole API pool: with none free
    // within `limits.search_heavy_wait_ms` (or its client past its share while others wait) it
    // answers 503. Every search takes its turns in one order, heavy then text: a text search
    // whose text turn is released after the index stage takes its heavy turn then, so it holds
    // none while it waits for the index; one that keeps its text turn for its Postgres read (one
    // character, which the index leaves to Postgres) takes its heavy turn first.
    let heavy = trending || q.related.is_some() || facets_asked(q.facet.as_deref())?.any();
    // A search's waits for its turns (heavy, plain read) end together: at most
    // `limits.search_heavy_wait_ms` from its first wait (set there).
    let mut turns_wait_until: Option<tokio::time::Instant> = None;
    let turns_wait = Duration::from_millis(state.config.search.heavy_wait_ms);
    let client_ip = client.as_ref().map(|axum::Extension(ClientAddr(ip))| *ip);
    // Held to the end of the search (a binding, not `_`).
    let mut _heavy_turn = None;
    if let Some(id) = &q.related {
        crate::suppression::refuse(&state.pool, id).await?;
    }
    // `related`: the resource's root (an alias reads as it).
    let related: Option<String> = match &q.related {
        Some(id) => Some(
            sqlx::query_scalar(
                "SELECT coalesce((SELECT root_id FROM resource_alias WHERE alias_id=$1),$1)",
            )
            .bind(id)
            .fetch_one(&state.pool)
            .await?,
        ),
        None => None,
    };
    // The start of a related search's window.
    let since = match &related {
        Some(_) => Some(
            at - if q.window.is_some() {
                trend_window(q.window.as_deref())?
            } else {
                chrono::Duration::days(state.config.search.related_window_days.into())
            },
        ),
        None => None,
    };
    let text_route = text_route(&q, &related, &key);
    // Catalogue cards nobody referenced, of the catalogues that are on: listed unless the search
    // asks for what only referenced links have (a social filter, an identifier, a venue, a
    // category, a time, a job posting's or a recipe's facts, references in a window, or a start).
    let catalogues: Vec<String> = state
        .config
        .catalogues
        .enabled_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let cards_allowed = !catalogues.is_empty() && catalogue_cards_allowed(&q, sort);
    let inputs = SearchInputs {
        state: &state,
        q: &q,
        tags: &tags,
        spatial: &spatial,
        at,
        sort,
        catalogues: &catalogues,
        client: client_ip,
    };
    if heavy && text_route.is_some_and(|t| t.trim().chars().count() == 1) {
        // It read nothing yet: a busy answer gives its heavy units back.
        match take_turn(
            &state.heavy_searches,
            client_ip,
            &mut turns_wait_until,
            turns_wait,
        )
        .await
        {
            Ok(turn) => _heavy_turn = Some(turn),
            Err(reason) => {
                crate::telemetry::search_heavy_busy(reason);
                return Ok(search_busy());
            }
        }
    }
    // Held to the end of the search (a binding, not `_`, so it is not dropped at once).
    let mut _postgres_turn = None;
    // The end of that turn's budget: the Postgres read it holds the turn for stops there.
    let mut postgres_deadline: Option<std::time::Instant> = None;
    let candidates = match text_route {
        Some(text) => match index_candidates(&inputs, text, trending, cards_allowed).await? {
            ControlFlow::Break(answer) => return Ok(answer),
            // A text the index leaves to Postgres keeps its turn while Postgres reads it.
            ControlFlow::Continue(found) => {
                _postgres_turn = found.turn;
                postgres_deadline = found.deadline;
                found.candidates
            }
        },
        None => None,
    };
    // The other heavy searches take their heavy turn here, after the index stage.
    if heavy && _heavy_turn.is_none() {
        match take_turn(
            &state.heavy_searches,
            client_ip,
            &mut turns_wait_until,
            turns_wait,
        )
        .await
        {
            Ok(turn) => _heavy_turn = Some(turn),
            Err(reason) => {
                crate::telemetry::search_heavy_busy(reason);
                // A text search has had its index stage read: it is charged in full.
                return Ok(if text_route.is_some() {
                    busy_search(SEARCH_BUSY)
                } else {
                    search_busy()
                });
            }
        }
    }
    let card_units = match read_card_units(
        &inputs,
        &candidates,
        &related,
        cards_allowed,
        &mut _postgres_turn,
        &mut postgres_deadline,
    )
    .await?
    {
        ControlFlow::Break(answer) => return Ok(answer),
        ControlFlow::Continue(units) => units,
    };
    // Cards built from a catalogue card are listed with the labels they show, which count as tags
    // as a card's do (with cards listed, in the referenced branch beside them; else in the plain
    // read, `backed`).
    let backed = cards_allowed
        && card_units.units.is_empty()
        && match catalogue_backed(&state.pool, postgres_deadline).await? {
            ControlFlow::Break(answer) => return Ok(answer),
            ControlFlow::Continue(backed) => backed,
        };
    let with_cards = !card_units.units.is_empty();
    let labelled: Vec<String> = crate::catalogue::join::joinable(&state.config.catalogues)
        .into_iter()
        .map(str::to_owned)
        .collect();

    let asked = facets_asked(q.facet.as_deref())?;
    let full_type_facets = asked.types
        && cards_allowed
        && query_text(&q).is_none()
        && tags.is_empty()
        && spatial.near.is_none()
        && spatial.bbox.is_none()
        && q.host.is_none()
        && q.closed != Some(true);
    let full_type_counts = if full_type_facets {
        full_catalogue_type_counts(
            &state.type_counts,
            &q,
            &catalogues,
            state.config.search.text_candidates,
        )?
    } else {
        None
    };
    let mut snapshot = None;
    let mut prefix = None;
    // A filtered page whose prefix missed reads a larger one (`limits.search_prefix_filtered_rows`,
    // when it is larger and within `limits.search_prefix_ties`) once, before it reads every match:
    // a narrow filter holds few of a prefix's resources.
    // From a catalogue of `limits.search_prefix_filtered_from` scored resources on, a filtered page
    // reads prefixes too, and a page of a prefix's or the text index's resources reads them by ID:
    // below it the whole read (one hash of every reference and occurrence) costs less than reading
    // a thousand resources one by one, and a narrow filter would pay for its prefixes and the whole
    // read.
    let by_id = (candidates.is_some() || prefix_order(&q, sort, None, asked).is_some())
        && scored_at_least(&state, state.config.search.prefix_filtered_from).await;
    let prefix_plan = prefix_order(&q, sort, candidates.as_ref(), asked)
        .filter(|(_, filtered)| !filtered || by_id);
    let mut larger = prefix_plan
        .filter(|(_, filtered)| *filtered)
        .map(|(order, _)| order)
        .filter(|_| {
            let search = &state.config.search;
            search.prefix_rows < search.prefix_filtered_rows
                && search.prefix_filtered_rows <= search.prefix_ties
        });
    if let Some((order, _)) = prefix_plan {
        match read_prefix(
            &state,
            order,
            state.config.search.prefix_rows,
            at,
            cursor.as_ref().map(|c| c.score),
            postgres_deadline,
        )
        .await?
        {
            ControlFlow::Break(answer) => return Ok(answer),
            ControlFlow::Continue(Some((tx, read))) => {
                snapshot = Some(tx);
                prefix = Some(read);
            }
            ControlFlow::Continue(None) => {}
        }
    }
    // A page Postgres reads whole outside a text turn (one whose prefixes missed, one ranked
    // otherwise, a heavy search) or from a filtered page's larger prefix takes one of
    // `limits.search_plain_reads` turns first, so such reads never
    // hold the whole API pool and the reads under a text turn (catalogue cards) keep connections:
    // with none free within `limits.search_heavy_wait_ms` of its first wait for a turn (a heavy
    // search's included; or its client past its share while others wait) it answers 503. A page
    // read from its first prefix reads about its own rows and takes none; a
    // read under a text turn is bounded by those turns, one restricted to the text index's
    // candidates by them. Held to the end of the search (a binding, not `_`).
    let plain = _postgres_turn.is_none() && candidates.is_none();
    let mut _plain_turn = None;
    let page = SearchPage {
        config: &state.config,
        q: &q,
        tags: &tags,
        key: &key,
        spatial: &spatial,
        reach: &reach,
        boost: &boost,
        at,
        cursor: &cursor,
        sort,
        trending,
        related: &related,
        since,
        candidates: &candidates,
        card_units: &card_units,
        catalogues: &catalogues,
        labelled: &labelled,
        with_cards,
        backed,
        asked,
        full_type_counts: full_type_counts.as_ref(),
        by_id,
    };
    let row = loop {
        if plain && prefix.is_none() && _plain_turn.is_none() {
            // A prefix that missed gives its snapshot back first: the whole read is one statement
            // (its revision with it), and the wait holds no connection.
            if let Some(tx) = snapshot.take() {
                tx.commit().await?;
            }
            match take_turn(
                &state.plain_reads,
                client_ip,
                &mut turns_wait_until,
                turns_wait,
            )
            .await
            {
                Ok(turn) => _plain_turn = Some(turn),
                Err(reason) => {
                    crate::telemetry::search_plain_busy(reason);
                    return Ok(search_busy());
                }
            }
        }
        let sql = page_statement(&page, prefix.as_ref())?;
        let explain = page_plan_statement(&page, prefix.as_ref())?;
        // A related page, and a page read from a prefix, is planned for its own parameters every
        // time: a cached generic plan guesses its sets hold a row or two and nests loops over
        // thousands (a prefix page's: the references of every resource read again per row, for
        // minutes at 100,000 resources).
        let persistent = related.is_none() && prefix.is_none();
        let row = match read_page_row(
            &state.pool,
            sql,
            explain,
            persistent,
            &mut snapshot,
            postgres_deadline,
        )
        .await?
        {
            ControlFlow::Break(answer) => return Ok(answer),
            ControlFlow::Continue(row) => row,
        };

        // Missed: a filtered page's larger prefix once, else the whole statement once (in the
        // same snapshot under a text turn).
        match prefix.take() {
            Some(missed) if !missed.holds(&row, q.limit.unwrap_or(50))? => {
                crate::telemetry::search_prefix("missed");
                // Not when the first held every score below the cursor (the larger would hold the
                // same), nor when its matches, as dense in the larger one, would not fill the page.
                let fills = missed.could_fill(
                    &row,
                    q.limit.unwrap_or(50),
                    state.config.search.prefix_filtered_rows as f64
                        / state.config.search.prefix_rows as f64,
                )?;
                if let Some(order) = larger.take().filter(|_| !missed.whole && fills) {
                    // In a snapshot of its own, which the page reads in too; outside a text turn
                    // after a plain-read turn, as a whole read (the wait holds no connection).
                    if let Some(tx) = snapshot.take() {
                        tx.commit().await?;
                    }
                    if plain && _plain_turn.is_none() {
                        match take_turn(
                            &state.plain_reads,
                            client_ip,
                            &mut turns_wait_until,
                            turns_wait,
                        )
                        .await
                        {
                            Ok(turn) => _plain_turn = Some(turn),
                            Err(reason) => {
                                crate::telemetry::search_plain_busy(reason);
                                return Ok(search_busy());
                            }
                        }
                    }
                    match read_prefix(
                        &state,
                        order,
                        state.config.search.prefix_filtered_rows,
                        at,
                        cursor.as_ref().map(|c| c.score),
                        postgres_deadline,
                    )
                    .await?
                    {
                        ControlFlow::Break(answer) => return Ok(answer),
                        ControlFlow::Continue(Some((tx, read))) => {
                            snapshot = Some(tx);
                            prefix = Some(read);
                        }
                        ControlFlow::Continue(None) => {}
                    }
                }
                continue;
            }
            Some(_) => {
                crate::telemetry::search_prefix("held");
                break row;
            }
            None => break row,
        }
    };
    // The snapshot's connection goes back before anything else the search reads.
    if let Some(tx) = snapshot.take() {
        tx.commit().await?;
    }
    let (items, next) = page_items(&row, q.limit.unwrap_or(50), at, filter, &state.cursor_mac)?;
    let facets = page_facets(&row, asked, page.full_type_counts)?;
    let etag = page_etag(&page, &row, &reach_revision, &state.config)?;
    search_response(&state, &headers, &page, etag, items, next, facets).await
}
/// The `reach` filter's set and the `boost` set of `q`'s viewer, `None` when not asked; a Nexus
/// that does not answer is a 502.
async fn reach_sets(
    state: &AppState,
    q: &SearchQuery,
) -> Result<
    (
        Option<crate::nexus::ReachSet>,
        Option<crate::nexus::ReachSet>,
    ),
    ApiError,
> {
    // The `reach` filter's set and the `boost` set, each read from Nexus (cached per viewer),
    // under one deadline: two reads take no longer than one may.
    let reach_deadline = state.nexus.reach_deadline();
    let mut sets = vec![];
    for kind in [&q.reach, &q.boost] {
        sets.push(match (&q.viewer, kind) {
            (Some(viewer), Some(kind)) => {
                let set = state.nexus.reach_by(viewer, kind, reach_deadline).await;
                Some(set.map_err(|e| {
                    tracing::warn!(error=%crate::resolver::log_error(&e),"reach unavailable");
                    ApiError(StatusCode::BAD_GATEWAY, "Nexus reach unavailable".into())
                })?)
            }
            _ => None,
        });
    }
    let boost = sets.pop().flatten();
    let reach = sets.pop().flatten();
    Ok((reach, boost))
}
/// The hash of the search a cursor pages (`PageCursor::filter`): `q` but its cursor, limit and
/// facets, with its ranking and the revisions of its reach sets, which are returned too.
fn search_filter(
    q: &SearchQuery,
    reach: &Option<crate::nexus::ReachSet>,
    boost: &Option<crate::nexus::ReachSet>,
) -> Result<(String, ReachRevisions), ApiError> {
    let mut fingerprint = q.clone();
    fingerprint.cursor = None;
    fingerprint.limit = None;
    // Facets count the filtered set and never change the rows, so a later page may ask for
    // other facets or none.
    fingerprint.facet = None;
    // The ranking itself, so a cursor never pages another order (`q` alone ranks by relevance).
    fingerprint.sort = effective_sort(q).map(str::to_owned);
    let revision_of = |set: &Option<crate::nexus::ReachSet>| {
        set.as_ref().map(|r| {
            let mut authors = r.authors.clone();
            authors.sort();
            authors.dedup();
            (
                blake3::hash(authors.join("\n").as_bytes())
                    .to_hex()
                    .to_string(),
                r.truncated,
            )
        })
    };
    let reach_revision = (revision_of(reach), revision_of(boost));
    let filter = blake3::hash(&serde_json::to_vec(&(&fingerprint, &reach_revision))?)
        .to_hex()
        .to_string();
    Ok((filter, reach_revision))
}
/// The text of `q` that the search reads its candidates for from the text index, if it does.
fn text_route<'q>(
    q: &'q SearchQuery,
    related: &Option<String>,
    key: &Option<KeyFilter>,
) -> Option<&'q str> {
    // A text search without a social filter, an exact identifier or a filter on a job posting's
    // or recipe's own facts (`remote`, `ingredient`) reads its best candidates
    // from the text index (`search_index`); the rest, and every search while the daemon's index
    // is not open yet, read Postgres alone.
    query_text(q).filter(|_| {
        q.reach.is_none()
            && q.author.is_none()
            && related.is_none()
            && q.in_collection.is_none()
            && key.is_none()
            && q.remote.is_none()
            && q.ingredient.is_none()
    })
}
/// The text index's candidates for `text`, with the turn and budget a text the index leaves to
/// Postgres keeps; nothing found (Postgres reads the text alone) when the index is unavailable.
/// With no turn, or past its budget, the search answers 503.
async fn index_candidates(
    inputs: &SearchInputs<'_>,
    text: &str,
    trending: bool,
    cards_allowed: bool,
) -> Stage<crate::search_index::Found> {
    let state = inputs.state;
    let mut query = text_query(
        inputs.q,
        text,
        inputs.tags,
        inputs.spatial,
        inputs.at,
        inputs.sort,
    )?;
    if cards_allowed {
        query.catalogues = inputs.catalogues.clone();
        query.labels = true;
    }
    // A trending page ranks by the references inside its window, which only Postgres
    // counts: it is given more candidates (those referenced last inside the window) and
    // ranks them.
    let cap = if trending {
        (state.config.search.text_candidates * TRENDING_CANDIDATES).min(TRENDING_MOST)
    } else {
        state.config.search.text_candidates
    };
    match state
        .search_index
        .candidates_for(&state.pool, query, cap, inputs.client)
        .await
    {
        Ok(found) => Ok(ControlFlow::Continue(found)),
        // Every turn was taken for the search's whole budget, it ran past it, or its client
        // runs its share of turns already: a 503, not a read of Postgres, which the same load
        // would hold up next. Asked again a second later, a turn is likely free.
        Err(error) if error.is::<crate::search_index::Busy>() => {
            // No turn: the index read nothing (unlike a search past its budget).
            Ok(ControlFlow::Break(
                if error.is::<crate::search_index::NoTurn>() {
                    not_run(text_search_busy())
                } else {
                    text_search_busy()
                },
            ))
        }
        Err(error) => {
            tracing::warn!(error=%crate::resolver::log_error(&error),"text index unavailable; this search reads Postgres");
            Ok(ControlFlow::Continue(crate::search_index::Found::default()))
        }
    }
}
/// The catalogue cards among the candidates, or without text the best known of those the
/// filters let in, read as units (`CardUnit`); none when cards are not listed. A read without
/// text takes a turn of the text searches (`postgres_turn`, its budget `postgres_deadline`);
/// with none, or past the budget, the search answers 503.
async fn read_card_units(
    inputs: &SearchInputs<'_>,
    candidates: &Option<crate::search_index::Candidates>,
    related: &Option<String>,
    cards_allowed: bool,
    postgres_turn: &mut Option<crate::search_index::Turn>,
    postgres_deadline: &mut Option<std::time::Instant>,
) -> Stage<CardUnits> {
    let (state, q) = (inputs.state, inputs.q);
    Ok(ControlFlow::Continue(match (candidates, cards_allowed) {
        (Some(found), true) => {
            let found: Vec<&crate::search_index::Candidate> =
                found.units.iter().filter(|c| c.card.is_some()).collect();
            card_units(&state.pool, inputs.catalogues, &found).await?
        }
        // Without text: under a turn of the text searches (their share per client and their
        // budget), each read stopping with that budget.
        (None, true) if query_text(q).is_none() && related.is_none() => {
            let Ok((turn, deadline)) = state.search_index.card_read_turn(inputs.client).await
            else {
                // No turn: nothing read.
                return Ok(ControlFlow::Break(not_run(text_search_busy())));
            };
            *postgres_turn = Some(turn);
            *postgres_deadline = Some(deadline);
            let read = best_known_cards(
                &state.pool,
                q,
                inputs.tags,
                inputs.spatial,
                inputs.catalogues,
                inputs.sort,
                state.config.search.text_candidates,
                None,
                *postgres_deadline,
            );
            match within_turn(*postgres_deadline, read).await {
                Some(Err(error)) if is_card_read_busy(&error) => {
                    return Ok(ControlFlow::Break(text_search_busy()))
                }
                Some(units) => units?,
                None => return Ok(ControlFlow::Break(text_search_busy())),
            }
        }
        // One character found inside names, which the text index leaves to Postgres: the best
        // known cards that hold it.
        (None, true)
            if postgres_turn.is_some()
                && related.is_none()
                && query_text(q).is_some_and(|t| t.trim().chars().count() == 1) =>
        {
            let read = best_known_cards(
                &state.pool,
                q,
                inputs.tags,
                inputs.spatial,
                inputs.catalogues,
                inputs.sort,
                state.config.search.text_candidates,
                query_text(q),
                *postgres_deadline,
            );
            match within_turn(*postgres_deadline, read).await {
                Some(Err(error)) if is_card_read_busy(&error) => {
                    return Ok(ControlFlow::Break(text_search_busy()))
                }
                Some(units) => units?,
                None => return Ok(ControlFlow::Break(text_search_busy())),
            }
        }
        _ => CardUnits::default(),
    }))
}
/// Whether any resource is built from a catalogue card (`resource.catalogue_card`), read within
/// the held turn's budget (`postgres_deadline`); past it, the search answers 503.
async fn catalogue_backed(
    pool: &PgPool,
    postgres_deadline: Option<std::time::Instant>,
) -> Stage<bool> {
    let read = async {
        let mut tx = begin_read(pool, postgres_deadline).await?;
        let backed = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM resource WHERE catalogue_card IS NOT NULL)",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| card_read_error(e, postgres_deadline))?;
        tx.commit()
            .await
            .map_err(|e| card_read_error(e, postgres_deadline))?;
        Ok::<bool, ApiError>(backed)
    };
    match within_turn(postgres_deadline, read).await {
        Some(Err(error)) if is_card_read_busy(&error) => Ok(ControlFlow::Break(text_search_busy())),
        Some(backed) => Ok(ControlFlow::Continue(backed?)),
        None => Ok(ControlFlow::Break(text_search_busy())),
    }
}
/// The order a page reads a prefix of `resource_score` in ([`rank_prefix`]), and whether it is
/// filtered: a page ranked by activity or by newest reference alone (no text, related seed,
/// boost or grouping) whose matches the text index does not choose and that asks for no facets.
/// A filter is any per-unit condition (type, place, time, host, tags, author, reach, ...): a
/// prefix's page with it holds when its last row outranks every resource left out, as an
/// unfiltered one does, and the prefix bounds every read of that page.
fn prefix_order(
    q: &SearchQuery,
    sort: Option<&str>,
    candidates: Option<&crate::search_index::Candidates>,
    asked: FacetsAsked,
) -> Option<(PrefixOrder, bool)> {
    let order = match sort {
        None | Some("relevance") | Some("activity") => PrefixOrder::Activity,
        Some("recent") => PrefixOrder::Recent,
        _ => return None,
    };
    let ranked_alone =
        query_text(q).is_none() && q.related.is_none() && q.boost.is_none() && q.collapse.is_none();
    (candidates.is_none() && ranked_alone && !asked.any()).then(|| (order, !lists_everything(q)))
}
/// The prefix a page in `order` reads ([`rank_prefix`], below `cursor`'s rank) and the
/// REPEATABLE READ snapshot it was read in, which the page reads in too; `None` (the snapshot
/// given back) when the page reads every match instead. Past the turn's budget
/// (`postgres_deadline`) or the pool's statement timeout, the search answers 503.
async fn read_prefix(
    state: &AppState,
    order: PrefixOrder,
    rows: usize,
    at: DateTime<Utc>,
    cursor: Option<f64>,
    postgres_deadline: Option<std::time::Instant>,
) -> Stage<Option<(sqlx::Transaction<'static, Postgres>, RankPrefix)>> {
    // The prefix reads and the page share one snapshot: a score written between them would be
    // in neither the prefix nor the page's revision. Under a text turn they stop with its budget
    // as the page does.
    let late_most = state.config.search.prefix_late as i64;
    let mut tx = state.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let read = async {
        keep_to_deadline(&mut tx, postgres_deadline).await?;
        let late: Vec<String> = sqlx::query_scalar(
            "SELECT resource_id FROM resource_score WHERE updated_at>$1 LIMIT $2",
        )
        .bind(at)
        .bind(late_most + 1)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| card_read_error(e, postgres_deadline))?;
        // An old cursor, or a reset that wrote every score anew: the page reads every match.
        if late.len() as i64 > late_most {
            return Ok(None);
        }
        rank_prefix(
            &mut tx,
            order,
            (rows as i64, state.config.search.prefix_ties as i64),
            at,
            cursor,
            &late,
        )
        .await
        .map_err(|e| card_read_error(e, postgres_deadline))
    };
    let prefix = match read.await {
        Err(error) if is_card_read_busy(&error) => {
            return Ok(ControlFlow::Break(text_search_busy()))
        }
        read => read?,
    };
    match prefix {
        Some(prefix) => Ok(ControlFlow::Continue(Some((tx, prefix)))),
        None => {
            tx.commit().await?;
            Ok(ControlFlow::Continue(None))
        }
    }
}
/// The page's statement: its card units, related, trending and boost sets, its rows and their
/// rank, the filters, the groups, the page, and its items, facets and revision. With `prefix`,
/// the rows are the prefix's resources.
fn page_statement(
    page: &SearchPage<'_>,
    prefix: Option<&RankPrefix>,
) -> Result<QueryBuilder<'static, Postgres>, ApiError> {
    page_statement_after(page, prefix, "")
}
/// [`page_statement`] after `head` (the plan a test records: `EXPLAIN ...`).
fn page_statement_after(
    page: &SearchPage<'_>,
    prefix: Option<&RankPrefix>,
    head: &str,
) -> Result<QueryBuilder<'static, Postgres>, ApiError> {
    let mut sql = QueryBuilder::<Postgres>::new(format!("{head}WITH "));
    if page.with_cards {
        push_card_units(&mut sql, &page.card_units.units, page.catalogues);
    }
    if let (Some(seed), Some(since)) = (page.related, page.since) {
        push_related_sets(&mut sql, page, seed, since);
    }
    if page.trending {
        push_trend(&mut sql, page)?;
    }
    if let (Some(boost), false) = (page.boost, page.trending) {
        push_boost_refs(&mut sql, boost);
    }
    // With `collapse=group`, a related group counts the shared taggers of its members that pass
    // the filters: those rows first (`related_pass`, each with its taggers and group), ranked
    // after them.
    let related_groups = page.related.is_some() && page.q.collapse.is_some();
    push_ranked_rows(&mut sql, page, related_groups);
    let bounded = bounded_resources(page, prefix);
    push_from(&mut sql, page, prefix, bounded.as_deref(), related_groups);
    push_filters(&mut sql, page, prefix, bounded.is_some())?;
    push_collapse(&mut sql, page, related_groups);
    push_page_cte(&mut sql, page);
    let counted = push_counted(&mut sql, page);
    push_page_items(&mut sql, page);
    push_facets(&mut sql, page, counted);
    Ok(sql)
}
/// The related search's sets, from `seed` (the resource's root) and its window from `since`, to
/// `related`: each related resource with its shared taggers (`n`), the newest of their
/// references and their authors.
fn push_related_sets(
    sql: &mut QueryBuilder<'_, Postgres>,
    page: &SearchPage<'_>,
    seed: &str,
    since: DateTime<Utc>,
) {
    let (q, at) = (page.q, page.at);
    // The resource, or its whole group; of those not opted out and their aliases, the links
    // with the newest tags in the window (one probe each), and on each a sample of its most
    // recent tags there, both read through the tags-only index; of the sample's authors in
    // reach the ones with the newest tag; and the most recent references each of them made
    // elsewhere in the window, once per resource.
    let search = &page.config.search;
    sql.push("related_seed AS (SELECT ")
        .push_bind(seed.to_owned())
        .push("::text AS resource_id UNION SELECT u.resource_id FROM group_unit u WHERE u.group_id=(SELECT group_id FROM group_unit WHERE unit_id=")
        .push_bind(seed.to_owned())
        .push(" AND group_id IS NOT NULL)), related_sources AS (SELECT s.resource_id FROM related_seed s JOIN resource d ON d.id=s.resource_id WHERE NOT d.suppressed AND coalesce(d.doc->'attributes'->>'opted_out','')<>'true'), related_ids AS (SELECT i.resource_id FROM (SELECT resource_id FROM related_sources UNION SELECT alias_id FROM resource_alias WHERE root_id IN (SELECT resource_id FROM related_sources)) i CROSS JOIN LATERAL (SELECT f.created_at FROM reference f WHERE f.resource_id=i.resource_id AND f.kind='tag' AND f.created_at>=")
        .push_bind(since)
        .push(" AND f.created_at<=")
        .push_bind(at)
        .push(" ORDER BY f.created_at DESC LIMIT 1) t ORDER BY t.created_at DESC,i.resource_id LIMIT ")
        .push_bind(search.related_seed_links as i64)
        .push("), related_taggers AS (SELECT f.author,max(f.created_at) AS at FROM related_ids i CROSS JOIN LATERAL (SELECT f.author,f.created_at FROM reference f WHERE f.resource_id=i.resource_id AND f.kind='tag' AND f.created_at>=")
        .push_bind(since)
        .push(" AND f.created_at<=")
        .push_bind(at)
        .push(" ORDER BY f.created_at DESC LIMIT ")
        .push_bind(search.related_tag_sample as i64)
        .push(") f WHERE true");
    scope(sql, q, page.reach);
    sql.push(" GROUP BY f.author ORDER BY at DESC,f.author LIMIT ")
        .push_bind(search.related_taggers as i64)
        .push("), related_refs AS (SELECT a.root AS resource_id,t.author,max(x.created_at) AS at FROM related_taggers t CROSS JOIN LATERAL (SELECT f.resource_id,f.created_at FROM reference f WHERE f.author=t.author AND f.kind<>'post' AND f.created_at>=")
        .push_bind(since)
        .push(" AND f.created_at<=")
        .push_bind(at)
        .push(" ORDER BY f.created_at DESC LIMIT ")
        .push_bind(search.related_refs_per_tagger as i64)
        .push(") x CROSS JOIN LATERAL (SELECT coalesce((SELECT root_id FROM resource_alias WHERE alias_id=x.resource_id),x.resource_id) AS root) a WHERE a.root NOT IN (SELECT resource_id FROM related_seed) GROUP BY 1,t.author), related AS (SELECT resource_id,count(*) AS n,max(at) AS at");
    // Its taggers: for its group's count (`eligible`) and the row's `because`.
    sql.push(",string_agg(author,' ') AS authors FROM related_refs GROUP BY resource_id");
    if q.collapse.is_none() {
        // A row needs a crowd, so it never mirrors one person's references.
        sql.push(" HAVING count(*)>=")
            .push_bind(search.related_min_shared as i64);
    }
    sql.push("), ");
}
/// A trending page's `trend`: each resource's references inside its window (and with
/// `collapse`, each group's, `group_trend`).
fn push_trend(sql: &mut QueryBuilder<'_, Postgres>, page: &SearchPage<'_>) -> Result<(), ApiError> {
    let (q, at) = (page.q, page.at);
    // References made inside the window, counted once for all rows (in the same reach),
    // relative to the instant the first page pinned.
    let since = at - trend_window(q.window.as_deref())?;
    // With `boost`, a reference by an author in the boost set counts twice.
    sql.push("trend AS (SELECT f.resource_id,count(*)");
    if let Some(boost) = page.boost {
        sql.push("+count(*) FILTER (WHERE f.author=ANY(")
            .push_bind(boost.authors.clone())
            .push("))");
    }
    sql.push(" AS n FROM effective_reference f WHERE f.created_at>=")
        .push_bind(since)
        .push(" AND f.created_at<=")
        .push_bind(at);
    scope(sql, q, page.reach);
    sql.push(" GROUP BY f.resource_id), ");
    if q.collapse.is_some() {
        // A collapsed row stands for its group: the window's references of every member
        // resource, each counted once (a feed's instances can share a group).
        sql.push("group_trend AS (SELECT m.group_id,sum(t.n) AS n FROM (SELECT DISTINCT group_id,resource_id FROM group_unit WHERE group_id IS NOT NULL) m JOIN trend t USING(resource_id) GROUP BY m.group_id), ");
    }
    Ok(())
}
/// `boost_refs`: per resource, the authors in the `boost` set who referenced it and the newest
/// of their references.
fn push_boost_refs(sql: &mut QueryBuilder<'_, Postgres>, boost: &crate::nexus::ReachSet) {
    // The authors in the boost set who referenced each resource, and the newest of their
    // references: read once by author (the set is bounded), never per candidate row.
    sql.push("boost_refs AS (SELECT f.resource_id,count(DISTINCT f.author) AS n,max(f.created_at) AS at FROM effective_reference f WHERE f.author=ANY(")
        .push_bind(boost.authors.clone())
        .push(") GROUP BY f.resource_id), ");
}
/// The start of the rows' set (`filtered`; `eligible` with `collapse`; `related_pass` for
/// related groups): every column of the row, and its rank in the page's order (a related row's
/// `because` with it).
fn push_ranked_rows(
    sql: &mut QueryBuilder<'_, Postgres>,
    page: &SearchPage<'_>,
    related_groups: bool,
) {
    let q = page.q;
    sql.push(if related_groups {
        "related_pass AS (SELECT r.*,rel.at AS rel_at,rel.authors AS rel_authors,gu.group_id AS rel_group"
    } else if q.collapse.is_some() {
        "eligible AS (SELECT r.*, "
    } else {
        "filtered AS (SELECT r.*, "
    });
    if related_groups {
        // Ranked once the rows that pass are known (`eligible` below).
    } else if let Some(since) = page.since {
        related_rank(sql, "rel", since);
    } else if page.trending && q.collapse.is_some() {
        sql.push("coalesce((SELECT g.n FROM group_unit u JOIN group_trend g USING(group_id) WHERE u.unit_id=r.unit_id),t.n)::double precision");
    } else if page.trending {
        sql.push("t.n::double precision");
    } else if page.sort == Some("distance") {
        sql.push("-");
        page.spatial.distance(sql);
    } else if page.sort == Some("start") {
        sql.push("-extract(epoch FROM r.start_at)::double precision");
    } else if page.sort == Some("recent") {
        if page.with_cards {
            sql.push("CASE WHEN r.fame IS NOT NULL THEN r.fame::double precision-2.0 ELSE coalesce(extract(epoch FROM s.newest_at),0)::double precision END");
        } else {
            sql.push("coalesce(extract(epoch FROM s.newest_at),0)::double precision");
        }
    } else {
        push_activity_rank(sql, page);
    }
    if !related_groups {
        sql.push(" AS rank");
    }
    if page.related.is_some() && !related_groups {
        // For `because`, on the page's rows only (`related_because`).
        sql.push(",rel.n AS because_n,rel.authors AS because_authors");
    }
}
/// The rank by activity: the activity score (with any boost) decayed to the page's instant; by
/// relevance, after the text's match; a catalogue card nobody referenced by its fame, below
/// every referenced unit.
fn push_activity_rank(sql: &mut QueryBuilder<'_, Postgres>, page: &SearchPage<'_>) {
    let (q, at) = (page.q, page.at);
    let text = query_text(q).filter(|_| page.sort == Some("relevance"));
    let indexed = text.is_some() && page.candidates.is_some();
    // By activity, a catalogue card nobody referenced comes after every referenced unit (whose
    // score is 0 or more), the best known first (`fame - 2`, below -1).
    let by_fame = page.with_cards && !indexed;
    if by_fame {
        sql.push("CASE WHEN r.fame IS NOT NULL THEN r.fame::double precision-2.0 ELSE ");
    }
    if indexed {
        // The text index's relevance times (1 + fame), plus the activity score (with any
        // boost) at its weight (`search_index::ACTIVITY_WEIGHT`).
        sql.push(format!(
            "c.relevance+{:?}*(",
            crate::search_index::ACTIVITY_WEIGHT
        ));
    } else if let Some(text) = text {
        // The match's whole points, plus the activity score (with any boost) mapped into
        // [0, 1) by a/(1+a), which keeps its order: it only breaks ties between matches
        // that are equally good.
        relevance(sql, q, page.reach, text);
        sql.push("+1.0-1.0/(1.0+greatest(0.0,");
    }
    sql.push("(coalesce(s.score * exp(-ln(2.0)*greatest(0,extract(epoch FROM (")
        .push_bind(at)
        .push("::timestamptz-s.updated_at)))/2592000.0),0)");
    if page.boost.is_some() {
        // `boost`: BOOST_WEIGHT · log1p(authors in the set who referenced it), halved every
        // 30 days since the newest of their references. Older than BOOST_HALF_LIVES halvings
        // it is nothing: the decay would underflow a double (a reference dated 1900).
        sql.push("+coalesce(CASE WHEN b.at<")
            .push_bind(at)
            .push(format!(
                "::timestamptz-interval '{} days' THEN 0 ELSE {BOOST_WEIGHT}*ln(1+b.n)*exp(-ln(2.0)*greatest(0,extract(epoch FROM (",
                BOOST_HALF_LIVES * 30
            ))
            .push_bind(at)
            .push("::timestamptz-b.at)))/2592000.0) END,0)");
    }
    sql.push(")::double precision");
    if indexed {
        sql.push(")");
    } else if text.is_some() {
        sql.push("))");
    }
    if by_fame {
        sql.push(" END");
    }
}
/// What the rows are read from (the related set, the referenced units and catalogue cards, or
/// `search_unit`), joined with the candidates, the scores, and the boost, group and trend sets
/// the rank reads. With `prefix` and cards listed, the referenced units are the prefix's.
fn push_from(
    sql: &mut QueryBuilder<'_, Postgres>,
    page: &SearchPage<'_>,
    prefix: Option<&RankPrefix>,
    bounded: Option<&[String]>,
    related_groups: bool,
) {
    let q = page.q;
    if page.related.is_some() {
        // Each related resource once, as its own card (never once per occurrence), looked up one
        // by one: the set is bounded, and a join would read every card.
        sql.push(" FROM related rel CROSS JOIN LATERAL (SELECT * FROM resource_unit u WHERE u.id=rel.resource_id OFFSET 0) r");
    } else if page.with_cards {
        // The referenced units (the candidates' resources, with text) and the catalogue cards,
        // each branch with its own filters as plain conditions: references and people's tags (and
        // the labels a card built from a catalogue card shows) on the referenced units, labels
        // (their tags) on the cards.
        sql.push(" FROM (SELECT su.*,CASE WHEN su.doc->'catalogue'->>'catalogue'=ANY(")
            .push_bind(page.labelled.clone())
            .push(") AND jsonb_typeof(su.doc->'labels')='array' THEN ARRAY(SELECT jsonb_array_elements_text(su.doc->'labels')) ELSE '{}'::text[] END AS labels,NULL::real AS fame,NULL::text[] AS hidden_by");
        push_units(sql, "su", bounded);
        sql.push(" WHERE true");
        if let Some(found) = page.candidates {
            sql.push(" AND su.id=ANY(")
                .push_bind(candidate_resources(&found.units))
                .push(")");
        }
        if let Some(prefix) = prefix {
            // A catalogue card nobody referenced ranks below every referenced unit (`fame -
            // 2`), so below the prefix's bound (0 or more): a page that holds has none.
            sql.push(" AND su.id=ANY(")
                .push_bind(prefix.ids.clone())
                .push(")");
        }
        push_referenced(sql, "su", q, page.reach, bounded.is_some());
        push_tags_or_labels(
            sql,
            "su",
            q,
            page.reach,
            page.tags,
            page.labelled,
            bounded.is_some(),
        );
        sql.push(" UNION ALL SELECT * FROM card_unit cu WHERE true");
        if !page.tags.is_empty() {
            sql.push(if q.match_mode.as_deref() == Some("all") {
                " AND cu.labels@>"
            } else {
                " AND cu.labels&&"
            })
            .push_bind(page.tags.clone());
        }
        sql.push(") r");
    } else {
        push_units(sql, "r", bounded);
    }
    if let Some(found) = page.candidates {
        push_candidate_join(sql, found, page.card_units);
    }
    sql.push(" LEFT JOIN resource_score s ON s.resource_id=r.id");
    if page.boost.is_some() && !page.trending {
        sql.push(" LEFT JOIN boost_refs b ON b.resource_id=r.id");
    }
    if related_groups {
        sql.push(" LEFT JOIN group_unit gu ON gu.unit_id=r.unit_id AND gu.group_id IS NOT NULL");
    }
    if page.trending {
        sql.push(" JOIN trend t ON t.resource_id=r.id");
    }
}
/// The resources a page's rows are read from one by one: the text index's candidates', or the
/// prefix's, each once; `None` for a page of every match, or of a catalogue too small to pay
/// (`by_id`).
fn bounded_resources(page: &SearchPage<'_>, prefix: Option<&RankPrefix>) -> Option<Vec<String>> {
    if !page.by_id {
        return None;
    }
    if let Some(found) = page.candidates {
        return Some(candidate_resources(&found.units));
    }
    prefix.map(|prefix| {
        let mut ids = prefix.ids.clone();
        ids.sort();
        ids.dedup();
        ids
    })
}
/// `search_unit` as `{alias}`: with `bounded`, only the units of those resources, each resource's
/// read by its ID (its row, its feed's occurrences, by index); else every unit. The view's
/// branches cannot be read by a list of IDs or a join: an occurrence's resource is behind its own
/// view, so a page of a thousand resources would read every occurrence.
fn push_units(sql: &mut QueryBuilder<'_, Postgres>, alias: &str, bounded: Option<&[String]>) {
    match bounded {
        Some(ids) => {
            sql.push(" FROM unnest(")
                .push_bind(ids.to_vec())
                .push(format!("::text[]) bounded(id) CROSS JOIN LATERAL (SELECT * FROM search_unit u WHERE u.id=bounded.id OFFSET 0) {alias}"));
        }
        None => {
            sql.push(format!(" FROM search_unit {alias}"));
        }
    }
}
/// The join of the rows with the text index's candidates (`found`) by unit, each with its
/// relevance (`c`).
fn push_candidate_join(
    sql: &mut QueryBuilder<'_, Postgres>,
    found: &crate::search_index::Candidates,
    card_units: &CardUnits,
) {
    // The candidates by unit, each with its relevance: the referenced ones, and the catalogue
    // cards still listed, each unit once (a card whose link a resource has is that resource; a
    // card merged into another is that card's unit, at the better relevance of the two).
    let listed: std::collections::HashMap<i64, &str> = card_units
        .units
        .iter()
        .map(|u| (u.card, u.unit_id.as_str()))
        .collect();
    // Each unit at its first (best) candidate's relevance; found by its words when any of its
    // candidates was (a merged unit's cards each matched in their own way).
    let mut at: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut joined: Vec<(&str, f64, bool)> = vec![];
    // A merged card is its own unit too (listed when the card it is merged into is not), and
    // lends the main card its relevance.
    for (unit, relevance, words) in found.units.iter().flat_map(|c| match c.card {
        None => vec![(c.unit_id.as_str(), c.relevance, c.words)],
        Some(card) => {
            let own = listed.get(&card).map(|u| (*u, c.relevance, c.words));
            let main = card_units
                .merged
                .get(&card)
                .and_then(|main| listed.get(main))
                .map(|u| (*u, c.relevance, c.words));
            main.into_iter().chain(own).collect()
        }
    }) {
        match at.get(unit) {
            Some(&i) => joined[i].2 |= words,
            None => {
                at.insert(unit, joined.len());
                joined.push((unit, relevance, words));
            }
        }
    }
    sql.push(" JOIN unnest(")
        .push_bind(joined.iter().map(|c| c.0.to_owned()).collect::<Vec<_>>())
        .push("::text[],")
        .push_bind(joined.iter().map(|c| c.1).collect::<Vec<_>>())
        .push("::float8[],")
        .push_bind(joined.iter().map(|c| c.2).collect::<Vec<_>>())
        .push("::bool[]) AS c(unit_id,relevance,words) ON c.unit_id=r.unit_id");
}
/// The rows' conditions: the candidates' or the prefix's resources (without cards listed), and
/// every filter of the search.
fn push_filters(
    sql: &mut QueryBuilder<'_, Postgres>,
    page: &SearchPage<'_>,
    prefix: Option<&RankPrefix>,
    per_row: bool,
) -> Result<(), ApiError> {
    let (q, at) = (page.q, page.at);
    sql.push(" WHERE true");
    if let (Some(found), false) = (page.candidates, page.with_cards) {
        // By resource first: an occurrence's unit ID is computed, its resource's is a key.
        sql.push(" AND r.id=ANY(")
            .push_bind(candidate_resources(&found.units))
            .push(")");
    }
    if let (Some(prefix), false) = (prefix, page.with_cards) {
        sql.push(" AND r.id=ANY(")
            .push_bind(prefix.ids.clone())
            .push(")");
    }
    if page.related.is_some() {
        // A post whose author has not opted in to search is never suggested, as it is never found by
        // its text, nor counts toward its group (`eligible` reads the rows that pass).
        sql.push(" AND coalesce(r.doc->'attributes'->>'opted_out','') <> 'true'");
    }
    page.spatial.apply(sql);
    if let Some(venue) = &q.venue {
        sql.push(" AND r.venue_id=").push_bind(venue.clone());
    }
    if let Some(collection) = q
        .in_collection
        .as_deref()
        .and_then(crate::collections::parse)
    {
        // The collection's references, read by author and path (the key's prefix); an alias's
        // count for its root.
        sql.push(" AND r.id IN (SELECT coalesce(a.root_id,f.resource_id) FROM reference f LEFT JOIN resource_alias a ON a.alias_id=f.resource_id WHERE ");
        crate::collections::push_items(sql, collection);
        sql.push(")");
    }
    if page.sort == Some("start") {
        sql.push(" AND r.start_at IS NOT NULL");
    }
    if let Some(types) = &q.type_name {
        // Any of the types, each with its subtypes: a path that holds one of them.
        sql.push(" AND r.type_path && ")
            .push_bind(search_types("type", types, SEARCH_TYPES_MAX)?);
    }
    if let Some(types) = &q.exclude_type {
        // None of the types, nor their subtypes: a card with a type whose path holds none of them.
        sql.push(" AND r.type IS NOT NULL AND NOT coalesce(r.type_path && ")
            .push_bind(search_types(
                "exclude_type",
                types,
                SEARCH_EXCLUDED_TYPES_MAX,
            )?)
            .push(",false)");
    }
    if let Some(remote) = q.remote {
        sql.push(" AND r.type_path @> ARRAY['JobPosting'] AND (coalesce(r.doc->'attributes'->>'remote','')='true')=")
            .push_bind(remote);
    }
    for term in ingredient_terms(q)? {
        // Whole words of the recipe's ingredient names (letters, digits, spaces, hyphens only).
        sql.push(" AND r.type_path @> ARRAY['Recipe'] AND coalesce(r.doc->'attributes'->>'ingredients','') ~* ")
            .push_bind(format!("\\m{term}\\M"));
    }
    if q.closed != Some(true) {
        // A job posting past its end is closed: listed only on request.
        sql.push(" AND NOT coalesce(r.type_path @> ARRAY['JobPosting'] AND r.end_at<=")
            .push_bind(at)
            .push(",false)");
    }
    if let Some(category) = &q.category {
        sql.push(" AND r.category=").push_bind(category.clone());
    }
    if let Some(hosts) = &q.host {
        // Any of the hosts, each exactly as the links' URLs name it.
        sql.push(" AND r.host=ANY(")
            .push_bind(search_hosts(hosts)?)
            .push(")");
    }
    // Exact identifiers: a source's live keys or facts on the resource, or a key an exact lookup
    // named it by (aliases read as roots); never a switched-off source's.
    if let Some(KeyFilter { keys, fact }) = page.key {
        sql.push(" AND r.id IN (SELECT resource_id FROM resource_key WHERE key=ANY(")
            .push_bind(keys.clone())
            .push(") AND expires_at>now() AND source NOT IN (SELECT source FROM also_on_source_off) UNION SELECT link_id FROM derived_link WHERE key=ANY(")
            .push_bind(keys.clone())
            .push(") AND expires_at>now() AND source NOT IN (SELECT source FROM also_on_source_off)");
        if let Some((names, value)) = fact {
            sql.push(" UNION SELECT resource_id FROM resource_fact WHERE name=ANY(")
                .push_bind(names.clone())
                .push(")")
                .push(" AND value=")
                .push_bind(value.clone())
                .push(" AND expires_at>now() AND source NOT IN (SELECT source FROM also_on_source_off)");
        }
        sql.push(")");
    }
    if let Some(text) = query_text(q) {
        sql.push(" AND (");
        if page.candidates.is_some() {
            // A unit the index found by its words still has text (a post found gone or emptied
            // since the index's last pass keeps its tags, not its words); any other candidate
            // matches as without the index.
            sql.push("c.words AND (coalesce(r.name,'')<>'' OR r.search_text<>''::tsvector) OR ");
        }
        push_text_match(sql, text);
        // A post whose author has not opted in to search is never found by its text.
        sql.push(") AND coalesce(r.doc->'attributes'->>'opted_out','') <> 'true'");
    }
    if page.related.is_none() && !page.with_cards {
        // (A related row is referenced by a sampled tagger, who is in scope.)
        push_referenced(sql, "r", q, page.reach, per_row);
    }
    if !page.with_cards {
        // People's tags, and the labels of the cards built from a catalogue card when there are any.
        let labelled: &[String] = if page.backed { page.labelled } else { &[] };
        push_tags_or_labels(sql, "r", q, page.reach, page.tags, labelled, per_row);
    }
    Ok(())
}
/// The related groups' `eligible` (ranked over the rows that pass), and with `collapse` the
/// rows one per group (`filtered`).
fn push_collapse(
    sql: &mut QueryBuilder<'_, Postgres>,
    page: &SearchPage<'_>,
    related_groups: bool,
) {
    if let (true, Some(since)) = (related_groups, page.since) {
        // Each row's group (or the row alone) over the rows that pass: its members' taggers
        // together, counted once, and the newest of their references. A window over the rows,
        // never a join of two of these sets, whose sizes the planner cannot know.
        sql.push("), eligible AS (SELECT ")
            .push(UNIT_COLUMNS)
            .push(",");
        related_rank(sql, "g", since);
        // For `because`, on the page's rows only (`related_because`).
        sql.push(" AS rank,g.n AS because_n,p.group_authors AS because_authors FROM (SELECT p.*,max(p.rel_at) OVER w AS group_at,string_agg(p.rel_authors,' ') OVER w AS group_authors FROM related_pass p WINDOW w AS (PARTITION BY coalesce(p.rel_group,p.id))) p CROSS JOIN LATERAL (SELECT count(DISTINCT a) AS n,p.group_at AS at FROM unnest(string_to_array(p.group_authors,' ')) a) g WHERE g.n>=")
            .push_bind(page.config.search.related_min_shared as i64);
    }
    if page.q.collapse.is_some() {
        // One row per group: the member with the most references (ties by ID), as itself.
        // The references are counted once, for the grouped rows only, through the base table's
        // index (their IDs and their aliases'), at most `collapse_refs_per_member` each: a popular
        // member costs the cap, not its history.
        let cap = page.config.search.collapse_refs_per_member as i64;
        sql.push("), grouped AS (SELECT DISTINCT x.id FROM eligible x JOIN group_unit g ON g.unit_id=x.unit_id AND g.group_id IS NOT NULL), grouped_ids AS (SELECT id AS root,id AS base FROM grouped UNION ALL SELECT a.root_id,a.alias_id FROM resource_alias a WHERE a.root_id IN (SELECT id FROM grouped)), grouped_refs AS (SELECT gi.root AS resource_id,least(sum(c.n),")
            .push_bind(cap)
            .push(") AS refs FROM grouped_ids gi CROSS JOIN LATERAL (SELECT count(*) AS n FROM (SELECT 1 FROM reference f WHERE f.resource_id=gi.base AND f.kind<>'post' LIMIT ")
            .push_bind(cap)
            .push(") x) c GROUP BY gi.root), filtered AS (SELECT DISTINCT ON(coalesce(u.group_id,e.unit_id)) e.* FROM eligible e LEFT JOIN group_unit u ON u.unit_id=e.unit_id AND u.group_id IS NOT NULL LEFT JOIN grouped_refs c ON c.resource_id=e.id ORDER BY coalesce(u.group_id,e.unit_id),coalesce(c.refs,0) DESC,");
        if page.with_cards {
            // A card and the listed resource of its link share the ID, the group and the
            // references: the resource is the row.
            sql.push("e.fame IS NOT NULL,");
        }
        sql.push("e.id,e.unit_id");
    }
}
/// `page`: the rows past the cursor, best ranked first, one more than the limit (with cards
/// listed, each unit once and no card a listed unit stands for).
fn push_page_cte(sql: &mut QueryBuilder<'_, Postgres>, page: &SearchPage<'_>) {
    if page.with_cards {
        // A catalogue card whose link a listed resource has is that resource: one row per unit,
        // the resource's. A card that another listed unit stands for (`hidden_by`: a referenced
        // card built from it or from its thing's card in another catalogue, the card it is merged
        // into) is left out, once every filter has passed: a unit that fails them hides nothing.
        let present = if page.q.collapse.is_some() {
            "eligible"
        } else {
            "filtered"
        };
        sql.push("), page AS (SELECT * FROM (SELECT DISTINCT ON (unit_id) * FROM (")
            .push(not_hidden("filtered", present))
            .push(") v ORDER BY unit_id,fame IS NOT NULL) d");
    } else {
        sql.push("), page AS (SELECT * FROM filtered");
    }
    if let Some(c) = page.cursor {
        sql.push(" WHERE (rank,unit_id)<(")
            .push_bind(c.score)
            .push(",")
            .push_bind(c.id.clone())
            .push(")");
    }
    sql.push(" ORDER BY rank DESC,unit_id DESC LIMIT ")
        .push_bind((page.q.limit.unwrap_or(50) + 1) as i64)
        .push(")");
}
/// The set the facets count, its name returned (`counted` with cards listed, which it adds).
fn push_counted(sql: &mut QueryBuilder<'_, Postgres>, page: &SearchPage<'_>) -> &'static str {
    // Facets count every matching link, collapsed or not: with cards, each unit once, as the page
    // lists it (the resource of a card's link, not the card).
    match (page.q.collapse.is_some(), page.with_cards) {
        (true, false) => "eligible",
        (false, false) => "filtered",
        (collapsed, true) => {
            let set = if collapsed { "eligible" } else { "filtered" };
            sql.push(", counted AS (SELECT DISTINCT ON (unit_id) * FROM (")
                .push(not_hidden(set, set))
                .push(") v ORDER BY unit_id,fame IS NOT NULL)");
            "counted"
        }
    }
}
/// The statement's `items`: the page's rows as JSON, each with its group hint, also-on links and
/// same-event or same-recording hints (a related row's `because` too).
fn push_page_items(sql: &mut QueryBuilder<'_, Postgres>, page: &SearchPage<'_>) {
    sql.push(" SELECT coalesce((SELECT jsonb_agg(");
    if page.related.is_some() {
        related_because(sql, "to_jsonb(p)", "p.because_n", "p.because_authors");
    } else {
        sql.push("to_jsonb(p)");
    }
    if page.config.groups.enabled {
        sql.push(" || jsonb_build_object('group',group_hint(p.unit_id),'also_on',also_on(p.unit_id,p.unit_id,8,true))");
    } else {
        sql.push(" || jsonb_build_object('also_on',also_on(p.unit_id,p.unit_id,8,false))");
    }
    if let Some((events, recordings)) = hint_flags(page.config) {
        sql.push(format!(
            " || jsonb_build_object('maybe_same',{})",
            maybe_same_sql("p.unit_id", "p.type_path", 3, events, recordings)
        ));
    }
    sql.push(" ORDER BY rank DESC,unit_id DESC) FROM page p),'[]') AS items, ");
}
/// The statement's `facets` (each asked one counted over `counted`, else NULL), then its
/// `revision` ([`REVISION`]).
fn push_facets(sql: &mut QueryBuilder<'_, Postgres>, page: &SearchPage<'_>, counted: &str) {
    let (q, asked) = (page.q, page.asked);
    sql.push("jsonb_build_object('type',");
    if asked.types && page.full_type_counts.is_some() {
        let ref_only = if page.with_cards {
            "r.fame IS NULL"
        } else {
            "true"
        };
        sql.push("jsonb_build_object('ref',coalesce((SELECT jsonb_agg(jsonb_build_object('type',type,'count',count)) FROM (SELECT r.type,count(DISTINCT r.unit_id) AS count FROM ")
            .push(counted)
            .push(" r WHERE ")
            .push(ref_only)
            .push(" AND r.type IS NOT NULL GROUP BY r.type) t),'[]'),'sub',coalesce((SELECT jsonb_agg(jsonb_build_object('type',type,'count',count)) FROM (SELECT c.type,count(DISTINCT c.id) AS count FROM (SELECT c.id,c.type,c.catalogue FROM (SELECT DISTINCT r.id FROM ")
            .push(counted)
            .push(" r WHERE ")
            .push(ref_only)
            .push(") ru JOIN resource x ON x.id=ru.id JOIN catalogue_card c ON c.id=x.catalogue_card WHERE x.catalogue_card IS NOT NULL UNION SELECT c.id,c.type,c.catalogue FROM (SELECT DISTINCT r.uri FROM ")
            .push(counted)
            .push(" r WHERE ")
            .push(ref_only)
            .push(") ru JOIN catalogue_card c ON c.uri=ru.uri) c WHERE c.catalogue=ANY(")
            .push_bind(page.catalogues.clone())
            .push(") GROUP BY c.type) s),'[]'))");
    } else if asked.types {
        sql.push("coalesce((SELECT jsonb_agg(jsonb_build_object('type',type,'count',count) ORDER BY count DESC,type) FROM (SELECT r.type,count(DISTINCT r.unit_id) AS count FROM ")
            .push(counted)
            .push(" r WHERE r.type IS NOT NULL GROUP BY r.type) t),'[]')");
    } else {
        sql.push("NULL");
    }
    sql.push(",'tags',");
    if asked.tags && page.with_cards {
        // People's tags and catalogue cards' labels together.
        sql.push("coalesce((SELECT jsonb_agg(to_jsonb(t) ORDER BY count DESC,label) FROM (SELECT l.label,count(DISTINCT l.unit_id) AS count FROM (SELECT r.unit_id,f.label FROM ")
            .push(counted)
            .push(" r JOIN effective_reference f ON r.id=f.resource_id WHERE f.label IS NOT NULL");
        scope(sql, q, page.reach);
        sql.push(" UNION ALL SELECT r.unit_id,x.label FROM ")
            .push(counted)
            .push(" r CROSS JOIN unnest(r.labels) x(label)) l GROUP BY l.label ORDER BY count DESC,l.label LIMIT ")
            .push_bind(FACET_LIST_CAP)
            .push(") t),'[]')");
    } else if asked.tags && page.backed {
        // People's tags and the labels of the cards built from a catalogue card together.
        sql.push("coalesce((SELECT jsonb_agg(to_jsonb(t) ORDER BY count DESC,label) FROM (SELECT l.label,count(DISTINCT l.unit_id) AS count FROM (SELECT r.unit_id,f.label FROM ")
            .push(counted)
            .push(" r JOIN effective_reference f ON r.id=f.resource_id WHERE f.label IS NOT NULL");
        scope(sql, q, page.reach);
        sql.push(" UNION ALL SELECT r.unit_id,x.label FROM ")
            .push(counted)
            .push(" r CROSS JOIN LATERAL jsonb_array_elements_text(CASE WHEN r.doc->'catalogue'->>'catalogue'=ANY(")
            .push_bind(page.labelled.clone())
            .push(") AND jsonb_typeof(r.doc->'labels')='array' THEN r.doc->'labels' ELSE '[]'::jsonb END) x(label) WHERE (SELECT x.catalogue_card FROM resource x WHERE x.id=r.id) IS NOT NULL) l GROUP BY l.label ORDER BY count DESC,l.label LIMIT ")
            .push_bind(FACET_LIST_CAP)
            .push(") t),'[]')");
    } else if asked.tags {
        sql.push("coalesce((SELECT jsonb_agg(to_jsonb(t) ORDER BY count DESC,label) FROM (SELECT f.label,count(DISTINCT r.unit_id) AS count FROM ")
            .push(counted)
            .push(" r JOIN effective_reference f ON r.id=f.resource_id WHERE f.label IS NOT NULL");

        scope(sql, q, page.reach);
        sql.push(" GROUP BY f.label ORDER BY count DESC,f.label LIMIT ")
            .push_bind(FACET_LIST_CAP)
            .push(") t),'[]')");
    } else {
        sql.push("NULL");
    }
    sql.push(",'host',");
    if asked.hosts {
        // One pass over the set: per host its count, a few of its links and the site name its
        // documents give most often that is not the host (ties by text, so the same set always
        // gives the same name), for the service's name (`HostFacet::site`, `lookups::host_site`). A host that
        // `pubky://` objects use is a user's key, not a service; a value over the filter's 256
        // bytes, or one with a comma (which `host=` reads as two), could not be filtered by.
        sql.push("coalesce((SELECT jsonb_agg(to_jsonb(t) ORDER BY count DESC,host) FROM (SELECT r.host,count(DISTINCT r.unit_id) AS count,(array_agg(DISTINCT r.uri ORDER BY r.uri))[1:")
            .push_bind(FACET_SITE_SAMPLE)
            .push("] AS uris,(SELECT n.s FROM unnest(array_agg(CASE WHEN btrim(r.doc->>'site') NOT IN ('',r.host,regexp_replace(r.host,'^www\\.','')) THEN r.doc->>'site' END)) n(s) WHERE n.s IS NOT NULL GROUP BY n.s ORDER BY count(*) DESC,n.s COLLATE \"C\" LIMIT 1) AS site FROM ")
            .push(counted)
            .push(" r WHERE r.host IS NOT NULL AND r.host<>'' AND octet_length(r.host)<=256 AND strpos(r.host,',')=0 GROUP BY r.host HAVING bool_and(r.uri NOT LIKE 'pubky://%') ORDER BY count DESC,r.host LIMIT ")
            .push_bind(FACET_LIST_CAP)
            .push(") t),'[]')");
    } else {
        sql.push("NULL");
    }
    sql.push(",'category',");
    if asked.categories {
        sql.push("coalesce((SELECT jsonb_agg(to_jsonb(t) ORDER BY count DESC,category) FROM (SELECT r.category,count(DISTINCT r.unit_id) AS count FROM ")
            .push(counted)
            .push(" r WHERE r.category IS NOT NULL AND octet_length(r.category)<=256 GROUP BY r.category ORDER BY count DESC,r.category LIMIT ")
            .push_bind(FACET_LIST_CAP)
            .push(") t),'[]')");
    } else {
        sql.push("NULL");
    }
    sql.push(format!(") AS facets, {REVISION} AS revision"));
}
/// The page's row: `sql` read in the prefix's `snapshot` when there is one, else in a
/// transaction of its own when it holds a turn's budget (`postgres_deadline`), else on the pool.
/// Past the budget or the pool's statement timeout, the search answers 503.
async fn read_page_row(
    pool: &PgPool,
    mut sql: QueryBuilder<'_, Postgres>,
    explain: Option<QueryBuilder<'_, Postgres>>,
    persistent: bool,
    snapshot: &mut Option<sqlx::Transaction<'static, Postgres>>,
    postgres_deadline: Option<std::time::Instant>,
) -> Stage<sqlx::postgres::PgRow> {
    // A read that holds a text-search turn (a text the index left to Postgres) stops with the
    // turn's budget, not the pool's 5 s: past it, the search answers as a busy index does.
    // The read runs in the prefix's snapshot when there is one, else in a transaction of
    // its own when it holds a turn's budget, else on the pool.
    let mut own = None;
    if postgres_deadline.is_some() && snapshot.is_none() {
        own = Some(pool.begin().await?);
    }
    let read = async {
        // A test's plan first, where the page reads (`record_page_plans`).
        if let Some(mut explain) = explain {
            let plan: Value = match snapshot.as_mut().or(own.as_mut()) {
                Some(tx) => explain.build_query_scalar().fetch_one(&mut **tx).await?,
                None => explain.build_query_scalar().fetch_one(pool).await?,
            };
            keep_page_plan(plan);
        }
        let read = match snapshot.as_mut().or(own.as_mut()) {
            Some(tx) => {
                keep_to_deadline(tx, postgres_deadline).await?;
                sql.build()
                    .persistent(persistent)
                    .fetch_one(&mut **tx)
                    .await
            }
            None => sql.build().persistent(persistent).fetch_one(pool).await,
        };
        // `query_canceled` under a turn: its budget ran out during the read; without one, the
        // pool's statement timeout did.
        read.map_err(|e| card_read_error(e, postgres_deadline))
    };
    let row = match read.await {
        Err(error) if is_card_read_busy(&error) => {
            return Ok(ControlFlow::Break(text_search_busy()))
        }
        read => read?,
    };
    if let Some(tx) = own {
        tx.commit().await?;
    }
    Ok(ControlFlow::Continue(row))
}
/// The page's items from its row, at most `limit`, and the next page's cursor when the row holds
/// more.
fn page_items(
    row: &sqlx::postgres::PgRow,
    limit: usize,
    at: DateTime<Utc>,
    filter: String,
    cursor_mac: &SimpleHmac<blake3::Hasher>,
) -> Result<(Vec<Value>, Option<String>), ApiError> {
    let mut items: Vec<Value> = serde_json::from_value(row.try_get("items")?)?;
    let has_more = items.len() > limit;
    items.truncate(limit);
    let next = if has_more {
        let last = items.last().expect("nonempty page");
        Some(
            PageCursor {
                score: last["rank"].as_f64().context("missing rank")?,
                id: last["unit_id"]
                    .as_str()
                    .context("missing resource ID")?
                    .into(),
                at,
                filter,
            }
            .encode(cursor_mac)?,
        )
    } else {
        None
    };
    Ok((items, next))
}
/// Merge referenced resource type counts and referenced catalogue-card subtractions from SQL
/// with the full stored catalogue counts per type.
fn merge_type_facets(
    value: &Value,
    stored: &std::collections::BTreeMap<String, i64>,
) -> Vec<TypeFacet> {
    let mut sub: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    if let Some(arr) = value["sub"].as_array() {
        for item in arr {
            if let (Some(t), Some(c)) = (item["type"].as_str(), item["count"].as_i64()) {
                *sub.entry(t.to_owned()).or_insert(0) += c;
            }
        }
    }
    let mut counts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for (t, &c) in stored {
        let kept = c.saturating_sub(sub.get(t).copied().unwrap_or(0));
        if kept > 0 {
            counts.insert(t.clone(), kept);
        }
    }
    if let Some(arr) = value["ref"].as_array() {
        for item in arr {
            if let (Some(t), Some(c)) = (item["type"].as_str(), item["count"].as_i64()) {
                if c > 0 {
                    *counts.entry(t.to_owned()).or_insert(0) += c;
                }
            }
        }
    }
    let mut sorted: Vec<(String, i64)> = counts.into_iter().filter(|(_, c)| *c > 0).collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sorted
        .into_iter()
        .map(|(type_name, count)| TypeFacet {
            type_path: model::type_path(&type_name),
            type_name,
            count,
        })
        .collect()
}
/// The facets asked for, from the row's `facets` (merging full stored catalogue counts when
/// [`SearchPage::full_type_counts`] is set).
fn page_facets(
    row: &sqlx::postgres::PgRow,
    asked: FacetsAsked,
    full_type_counts: Option<&std::collections::BTreeMap<String, i64>>,
) -> Result<Option<Facets>, ApiError> {
    Ok(if asked.any() {
        let values: Value = row.try_get("facets")?;
        let list = |key: &str| values[key].as_array().cloned();
        Some(Facets {
            tags: list("tags").map(|v| {
                v.into_iter()
                    .map(|v| TagFacet {
                        label: v["label"].as_str().unwrap_or_default().into(),
                        count: v["count"].as_i64().unwrap_or(0),
                    })
                    .collect()
            }),
            types: list("type")
                .map(|v| {
                    v.into_iter()
                        .map(|v| {
                            let type_name = v["type"].as_str().unwrap_or_default();
                            TypeFacet {
                                type_path: model::type_path(type_name),
                                type_name: type_name.into(),
                                count: v["count"].as_i64().unwrap_or(0),
                            }
                        })
                        .collect()
                })
                .or_else(|| {
                    full_type_counts.map(|stored| merge_type_facets(&values["type"], stored))
                }),
            hosts: list("host").map(|v| {
                v.into_iter()
                    .map(|v| {
                        let host = v["host"].as_str().unwrap_or_default();
                        let uris: Vec<&str> = v["uris"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect();
                        HostFacet {
                            site: crate::lookups::host_site(host, &uris, v["site"].as_str()),
                            host: host.into(),
                            count: v["count"].as_i64().unwrap_or(0),
                        }
                    })
                    .collect()
            }),
            categories: list("category").map(|v| {
                v.into_iter()
                    .map(|v| CategoryFacet {
                        category: v["category"].as_str().unwrap_or_default().into(),
                        count: v["count"].as_i64().unwrap_or(0),
                    })
                    .collect()
            }),
        })
    } else {
        None
    })
}
/// The page's ETag: the hash of the search, the row's `revision`, the reach sets' revisions and
/// what else changes the page without a write.
fn page_etag(
    page: &SearchPage<'_>,
    row: &sqlx::postgres::PgRow,
    reach_revision: &ReachRevisions,
    config: &Config,
) -> Result<String, ApiError> {
    let revision: Value = row.try_get("revision")?;
    Ok(format!(
        "\"{}\"",
        // Relative times (`from=now`) resolve per request: hash the resolved window too. A
        // trending or related page counts references in a window that ends at the request's
        // instant: its minute is hashed, so the page is not answered 304 once rows have left
        // the window with no write in between.
        blake3::hash(&serde_json::to_vec(&(
            page.q,
            revision,
            reach_revision,
            page.spatial.from,
            page.spatial.to,
            (page.trending || page.related.is_some()).then(|| page.at.timestamp().div_euclid(60)),
            SEARCH_SHAPE,
            // The text index lags the database by a pass: its own revision.
            page.candidates.as_ref().map(|c| c.revision),
            // The catalogues that are on, and the sources their cards' images come from while they
            // run: switching one off changes what is listed or shown.
            (page.catalogues, enrichment::sources(config)),
            // The stored cards by type when used: a new count moves them without moving
            // `search_revision`.
            page.full_type_counts,
        ))?)
        .to_hex()
    ))
}
/// The search's answer: 304 when `If-None-Match` names `etag`, else the page's cards (with their
/// references and labels), the next page's cursor and the facets; with the ETag and a 30 s
/// `Cache-Control`, or neither when the cards' catalogue images could not be read.
async fn search_response(
    state: &AppState,
    headers: &HeaderMap,
    page: &SearchPage<'_>,
    etag: String,
    items: Vec<Value>,
    next: Option<String>,
    facets: Option<Facets>,
) -> Result<Response, ApiError> {
    // A page whose catalogue images could not be read is not kept, nor answered 304 later.
    let mut whole = true;
    let mut response = if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| {
            h.split(',')
                .any(|v| v.trim().trim_start_matches("W/") == etag || v.trim() == "*")
        }) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mut cards = items.iter().map(card).collect::<Result<Vec<_>, _>>()?;
        // The rows read from their catalogue: a stored link's has no `fame`.
        let unshared = cards.iter().zip(&items);
        let unshared = unshared.filter(|(_, item)| !item["fame"].is_null());
        let unshared = unshared.map(|(card, _)| card.id.clone()).collect();
        whole = enrichment::show(
            &state.pool,
            &state.config,
            state.images.as_ref(),
            &mut cards.iter_mut().collect::<Vec<_>>(),
            &unshared,
            LINKS_LISTED,
        )
        .await;
        with_refs(&state.pool, cards.iter_mut()).await?;
        for (card, item) in cards.iter_mut().zip(&items) {
            // A catalogue card's source labels, a resource built from one its card's (from its
            // stored card); `[]` on every other row.
            let listed: Vec<String> = item["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l.as_str().map(str::to_owned))
                .collect();
            card.labels = Some(if listed.is_empty() {
                card.labels.take().unwrap_or_default()
            } else {
                listed
            });
        }
        shown(cards.iter_mut(), &state.config);
        for card in cards.iter_mut().filter(|c| c.labels.is_none()) {
            card.labels = Some(vec![]);
        }
        Json(SearchResponse {
            items: cards,
            cursor: next,
            reach_truncated: [page.reach, page.boost]
                .iter()
                .any(|set| set.as_ref().is_some_and(|r| r.truncated)),
            facets,
        })
        .into_response()
    };
    if whole {
        response
            .headers_mut()
            .insert(header::ETAG, etag.parse().expect("hash header"));
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(match whole {
            true => "public, max-age=30",
            false => "no-store",
        }),
    );
    if page
        .q
        .q
        .as_deref()
        .is_some_and(crate::capability::contains_credential)
    {
        keep_uncached(&mut response);
    }
    Ok(response)
}

async fn read(
    pool: &PgPool,
    images: Option<&enrichment::Reader>,
    id: &str,
    config: &Config,
) -> Result<Option<ResourceDetail>, ApiError> {
    let value: Option<Value> =
        sqlx::query_scalar(&[
            "SELECT to_jsonb(r)||jsonb_build_object('group',CASE WHEN $2 THEN group_hint(r.id) END,'maybe_same',",
            &maybe_same_sql("r.id", "r.type_path", 10, "$3", "$4"),
            ",'also_on',also_on(r.id,r.id,256,$2),'aliases',coalesce((SELECT jsonb_agg(uri ORDER BY uri) FROM (SELECT x.uri FROM resource_alias a JOIN resource x ON x.id=a.alias_id WHERE a.root_id=r.id ORDER BY x.uri LIMIT 50) s),'[]'),'keys',coalesce((SELECT jsonb_agg(key ORDER BY key COLLATE \"C\") FROM resource_key WHERE resource_id=r.id AND expires_at>now() AND source NOT IN (SELECT source FROM also_on_source_off)),'[]'),'facts',(SELECT jsonb_object_agg(name,vals) FROM (SELECT name,string_agg(value,'; ' ORDER BY value) AS vals FROM resource_fact WHERE resource_id=r.id AND expires_at>now() AND source NOT IN (SELECT source FROM also_on_source_off) GROUP BY name) f)) FROM resource_document r WHERE r.id=coalesce((SELECT root_id FROM resource_alias WHERE alias_id=$1),$1)",
        ]
        .concat())
            .bind(id)
            .bind(config.groups.enabled)
            .bind(same_event(config))
            .bind(same_recording(config))
            .fetch_optional(pool)
            .await?;
    // Taken down since the request's own check.
    if value.as_ref().is_some_and(|v| v["suppressed"] == true) {
        return Err(crate::suppression::unavailable());
    }
    let Some(mut detail) = value.as_ref().map(detail).transpose()? else {
        return Ok(None);
    };
    enrichment::open(pool, config, images, &mut detail.card, LINKS_READ).await;
    with_refs(pool, std::iter::once(&mut detail.card)).await?;
    music_identity::keys(pool, &mut detail).await?;
    crate::suppression::strip_detail(pool, &mut detail).await?;
    shown_detail(&mut detail, config);
    Ok(Some(detail))
}
/// A read's JSON, cacheable for 30 seconds like a search page, with an ETag of its content; 304
/// when `If-None-Match` names it.
fn tagged<T: Serialize>(headers: &HeaderMap, value: &T) -> Result<Response, ApiError> {
    let body = serde_json::to_vec(value)?;
    let etag = format!("\"{}\"", &blake3::hash(&body).to_hex()[..32]);
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| {
            h.split(',')
                .any(|v| v.trim().trim_start_matches("W/") == etag || v.trim() == "*")
        });
    let mut response = if unchanged {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (
            [(header::CONTENT_TYPE, "application/json")],
            axum::body::Body::from(body),
        )
            .into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::ETAG, etag.parse().expect("hash header"));
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("public, max-age=30"),
    );
    Ok(response)
}
#[utoipa::path(get,tag="Previews",path="/v1/resources/{id}",params(("id"=String,Path,description="32 lowercase hex resource ID")),responses((status=200,body=ResourceDetail,description="The card"),(status=304,description="ETag unchanged"),(status=400,description="Invalid ID"),(status=404,description="Unknown resource"),(status=451,description="The item was taken down on this instance")))]
pub async fn resource(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    if !model::valid_id(&id) {
        return Err(ApiError::bad("invalid resource ID"));
    }
    crate::suppression::refuse(&state.pool, &id).await?;
    let detail = match read(&state.pool, state.images.as_ref(), &id, &state.config).await? {
        Some(detail) => {
            opened(&state, &detail).await;
            Some(detail)
        }
        None => read_unshared(&state.pool, state.images.as_ref(), &id, &state.config).await?,
    }
    .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "resource not found".into()))?;
    let mut detail = detail;
    place_hints(&state.pool, &state.config, &mut detail).await?;
    tagged(&headers, &detail)
}
/// A card someone opens whose refresh is due is read again first (`store::opened`): the
/// workers are woken for it. A card built from a
/// catalogue card reads its extras again once they are old. Best effort: the read answers
/// whatever these writes do.
async fn opened(state: &AppState, detail: &ResourceDetail) {
    match store::opened(&state.pool, &detail.card.id).await {
        Ok(true) => state.wake.notify_waiters(),
        Ok(false) => {}
        Err(error) if open_warning_due() => {
            tracing::warn!(resource_id = %detail.card.id, kind = crate::resolver::error_class(&error), "an opened card's refresh was not moved forward (logged at most once a minute)")
        }
        Err(_) => {}
    }
    if detail.card.labels.is_some() {
        if let Err(error) = crate::catalogue::extras::opened(&state.pool, &detail.card.id).await {
            if open_warning_due() {
                tracing::warn!(resource_id = %detail.card.id, kind = crate::resolver::error_class(&error), "an opened catalogue card's extras were not marked (logged at most once a minute)");
            }
        }
    }
}
/// Whether a failed write of an open is logged now: at most once a minute, so a database that
/// refuses writes doesn't log every read.
fn open_warning_due() -> bool {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = Utc::now().timestamp();
    let last = LAST.load(Ordering::Relaxed);
    now - last >= 60
        && LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}
/// The card of a catalogue card nobody shared, by the resource ID of its own link
/// (`catalogue::join::unshared`): built from the catalogue as a shared card is, with no tags,
/// references or group. Nothing is stored.
async fn read_unshared(
    pool: &PgPool,
    images: Option<&enrichment::Reader>,
    id: &str,
    config: &Config,
) -> Result<Option<ResourceDetail>, ApiError> {
    read_unshared_with(pool, images, id, config, false).await
}
/// The caps of an unshared card's `maybe_same` and `also_on`: a read's (10 and 256) and a lookup
/// card's (3 and 8), as for stored cards.
const UNSHARED_READ_CAPS: (i64, i64) = (10, LINKS_READ as i64);
const UNSHARED_LOOKUP_CAPS: (i64, i64) = (3, LINKS_LISTED as i64);
/// The most `also_on` entries of a read card, and of one listed by a search or a lookup.
const LINKS_READ: usize = 256;
const LINKS_LISTED: usize = 8;
/// The most catalogue cards nobody shared one lookup answers; the entries past them are skipped
/// as unknown ones are.
pub const LOOKUP_UNSHARED: usize = 8;
/// [`read_unshared`], or with `listed` a lookup's card: under its caps, and an image it lacks is
/// left to the background fill, as a search's cards'.
async fn read_unshared_with(
    pool: &PgPool,
    images: Option<&enrichment::Reader>,
    id: &str,
    config: &Config,
    listed: bool,
) -> Result<Option<ResourceDetail>, ApiError> {
    let caps = if listed {
        UNSHARED_LOOKUP_CAPS
    } else {
        UNSHARED_READ_CAPS
    };
    // An imported OSM place nobody shared: the card the OSM route builds from it, as a shared
    // OSM link shows it (its values come from the catalogue, never from a resource row).
    let osm = if config.catalogues.enabled(crate::catalogue::Catalogue::Osm) {
        crate::catalogue::osm::card_by_link(pool, id).await?
    } else {
        None
    };
    let (uri, name, doc, keys, member, category, osm_object) = match osm {
        Some(card) => {
            let Some((doc, _)) = crate::catalogue::osm::document(&card, config.osm.ttl_secs) else {
                return Ok(None);
            };
            let object = crate::links::osm::parse_id(&card.uri);
            let category = doc.category.clone();
            (
                card.uri.clone(),
                card.name.clone(),
                doc,
                vec![format!("osm:{}", card.source_id)],
                None,
                category,
                object,
            )
        }
        None => {
            let catalogues = crate::catalogue::join::joinable(&config.catalogues);
            let Some(card) = crate::catalogue::join::unshared(pool, &catalogues, id).await? else {
                return Ok(None);
            };
            let Some(doc) = crate::catalogue::join::document(&card, &card.uri) else {
                return Ok(None);
            };
            // The group of the links built from the card or related to it, when one is stored,
            // and its members as `also_on` (that member first, as another member lists it):
            // their tags show with the card.
            let member = crate::catalogue::join::member(pool, &card).await?;
            let keys = crate::catalogue::join::backed_keys(&card);
            (
                card.uri.clone(),
                card.name.clone(),
                doc,
                keys,
                member,
                None,
                None,
            )
        }
    };
    let host = crate::catalogue::card_host(&uri);
    // A root that is no web link lists its web page as an alias (by-uri answers it by that page).
    let aliases: Vec<String> = crate::catalogue::root_page(&uri)
        .map(|(page, _)| page)
        .into_iter()
        .collect();
    let value: Value = sqlx::query_scalar(&[
        "SELECT jsonb_build_object('id',$1::text,'uri',$5::text,'host',$6::text,'type',$7::text,'type_path',to_jsonb($2::text[]),'name',$8::text,'category',$14::text,'doc',$9::jsonb,'resolver',NULL,'resolved_at',NULL,'refresh_at',NULL,'status','ok','osm_type',$15::text,'osm_id',$16::bigint)||jsonb_build_object('group',CASE WHEN $12 AND $11::text IS NOT NULL THEN group_hint($11) END,'maybe_same',",
        &maybe_same_sql("$1::text", "$2::text[]", caps.0 as u32, "$3", "$4"),
        // The member first, as another member lists it, then the member's own; `caps.1` in all.
        &format!(",'also_on',CASE WHEN $11::text IS NULL OR NOT $12 THEN '[]'::jsonb ELSE (SELECT coalesce(jsonb_agg(e ORDER BY n),'[]'::jsonb) FROM (SELECT e,n FROM jsonb_array_elements(coalesce((SELECT jsonb_agg(e) FROM jsonb_array_elements(also_on((SELECT u.unit_id FROM group_unit u JOIN group_unit me ON me.group_id=u.group_id WHERE me.unit_id=$11 AND u.unit_id<>$11 AND u.group_id IS NOT NULL ORDER BY u.unit_id LIMIT 1),'',{0},true)) e WHERE e->>'id'=$11),'[]'::jsonb)||also_on($11,'',{0},$12)) WITH ORDINALITY AS a(e,n) ORDER BY n LIMIT {0}) x) END,'aliases',to_jsonb($13::text[]),'keys',to_jsonb($10::text[]),'facts',NULL)", caps.1),
    ]
    .concat())
    .bind(id)
    .bind(&doc.type_path)
    .bind(same_event(config))
    .bind(same_recording(config))
    .bind(&uri)
    .bind(host)
    .bind(&doc.type_name)
    .bind(&name)
    .bind(serde_json::to_value(&doc)?)
    .bind(keys)
    .bind(member)
    .bind(config.groups.enabled)
    .bind(aliases)
    .bind(category)
    .bind(osm_object.as_ref().map(|o| o.osm_type.clone()))
    .bind(osm_object.as_ref().map(|o| o.id))
    .fetch_one(pool)
    .await?;
    let mut detail = detail(&value)?;
    let links = caps.1 as usize;
    if listed {
        let card = &mut [&mut detail.card];
        enrichment::show(pool, config, images, card, &Default::default(), links).await;
    } else {
        enrichment::open(pool, config, images, &mut detail.card, links).await;
    }
    with_refs(pool, std::iter::once(&mut detail.card)).await?;
    crate::suppression::strip_detail(pool, &mut detail).await?;
    Ok(Some(detail))
}

/// The catalogue cards a map view counts one by one (`x`, `y`, `n` rows, each branch after a
/// `UNION ALL`): one branch per catalogue whose cards have places, its name a literal, so the
/// planner reads that catalogue's partial point index (a bound list of names matches none of
/// them).
fn push_cluster_cards(
    sql: &mut QueryBuilder<'_, Postgres>,
    catalogues: &[String],
    boxes: &[[f64; 4]],
    types: Option<&Vec<String>>,
    excluded: Option<&Vec<String>>,
    tags: &[String],
    all: bool,
) {
    for catalogue in catalogues
        .iter()
        .filter_map(|c| crate::catalogue::Catalogue::parse(c))
        .filter(|c| c.placed())
    {
        sql.push(format!(
            " UNION ALL SELECT ST_X(c.point),ST_Y(c.point),1 FROM catalogue_card c WHERE c.catalogue='{}' AND c.point IS NOT NULL AND (",
            catalogue.name()
        ));
        for (i, b) in boxes.iter().enumerate() {
            if i > 0 {
                sql.push(" OR ");
            }
            sql.push("c.point && ST_MakeEnvelope(");
            for (j, n) in b.iter().enumerate() {
                if j > 0 {
                    sql.push(",");
                }
                sql.push_bind(*n);
            }
            sql.push(",4326)");
        }
        sql.push(")");
        if let Some(types) = types {
            sql.push(" AND c.type=ANY(")
                .push_bind(types.clone())
                .push(")");
        }
        if let Some(types) = excluded {
            sql.push(" AND NOT c.type=ANY(")
                .push_bind(types.clone())
                .push(")");
        }
        if !tags.is_empty() {
            sql.push(if all {
                " AND c.labels@>"
            } else {
                " AND c.labels&&"
            })
            .push_bind(tags.to_vec());
        }
    }
}
/// `GET /v1/map/clusters`: the parameters. Filters are search's (`GET /v1/search`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct ClusterQuery {
    /// The map view: `min_lon,min_lat,max_lon,max_lat`, as search's `bbox`.
    pub bbox: String,
    /// The map's zoom, 0–20: a cell is 360 / 2^(zoom+2) degrees wide and high (a quarter of a
    /// map tile).
    pub zoom: u8,
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    pub exclude_type: Option<String>,
    pub tags: Option<String>,
    #[serde(rename = "match")]
    pub match_mode: Option<String>,
    pub author: Option<String>,
    pub reach: Option<String>,
    pub viewer: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub referenced: Option<bool>,
}
/// The clusters of one map view.
#[derive(Serialize, ToSchema)]
pub struct MapClusters {
    pub zoom: u8,
    /// A cell's width and height, in degrees.
    pub cell_degrees: f64,
    /// Everything counted in the view.
    pub total: i64,
    /// One per cell that holds anything, the fullest first.
    pub clusters: Vec<MapCluster>,
}
/// One map cell's count.
#[derive(Serialize, ToSchema)]
pub struct MapCluster {
    /// The cell: `[min_lon, min_lat, max_lon, max_lat]`.
    pub bbox: [f64; 4],
    pub count: i64,
    /// The mean of the points counted: where to draw the cluster.
    pub point: model::Point,
    /// The search that lists the cell's cards: these filters with the cell as `bbox`.
    pub search: String,
}
/// The zoom up to which catalogue cards are counted from their cells' totals.
pub const MAP_CELL_ZOOM: u8 = 12;
/// Cluster requests answered at once; one more is a 503. Public for the tests that fill it.
pub static MAP_TURNS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
/// The most of [`MAP_TURNS`] one client holds at once (by IPv4 address or IPv6 /64, as text
/// search counts its share): one client's wide views leave the other turns to others.
pub const MAP_TURNS_PER_CLIENT: usize = 2;
static MAP_CLIENTS: std::sync::Mutex<BTreeMap<std::net::IpAddr, usize>> =
    std::sync::Mutex::new(BTreeMap::new());
/// One map clusters count's turn, given back when dropped.
pub struct MapTurn {
    _permit: tokio::sync::SemaphorePermit<'static>,
    client: Option<std::net::IpAddr>,
}
impl Drop for MapTurn {
    fn drop(&mut self) {
        if let (Some(client), Ok(mut clients)) = (self.client, MAP_CLIENTS.lock()) {
            if let Some(n) = clients.get_mut(&client) {
                *n -= 1;
                if *n == 0 {
                    clients.remove(&client);
                }
            }
        }
    }
}
/// A turn for a count of `client`'s, now: none when all four are taken or the client holds its
/// share.
pub fn map_turn(client: Option<std::net::IpAddr>) -> Option<MapTurn> {
    let client = client.map(crate::search_index::share_key);
    let mut clients = MAP_CLIENTS.lock().ok()?;
    if client.is_some_and(|c| clients.get(&c).copied().unwrap_or(0) >= MAP_TURNS_PER_CLIENT) {
        return None;
    }
    let permit = MAP_TURNS.try_acquire().ok()?;
    if let Some(c) = client {
        *clients.entry(c).or_default() += 1;
    }
    Some(MapTurn {
        _permit: permit,
        client,
    })
}
#[utoipa::path(get,tag="Search",path="/v1/map/clusters",params(ClusterQuery),responses((status=200,body=MapClusters,description="A count per map cell in the view"),(status=400,description="Invalid parameters, or a view of more than `limits.map_cluster_cells` cells at its zoom"),(status=429,description="Over the per-client budget: a count costs a unit, `limits.reach_cost` with `reach`"),(status=501,description="wot_2 asked of an instance whose Nexus serves no reach set"),(status=502,description="Nexus reach unavailable"),(status=503,description="Busy, or the view too large for its filter (a `tags` filter over a wide view)")))]
pub async fn map_clusters(
    State(state): State<AppState>,
    client: Option<axum::Extension<ClientAddr>>,
    Query(c): Query<ClusterQuery>,
) -> Result<Response, ApiError> {
    if c.zoom > 20 {
        return Err(ApiError::bad("zoom is 0–20"));
    }
    let q = SearchQuery {
        type_name: c.type_name.clone(),
        exclude_type: c.exclude_type.clone(),
        tags: c.tags.clone(),
        match_mode: c.match_mode.clone(),
        author: c.author.clone(),
        reach: c.reach.clone(),
        viewer: c.viewer.clone(),
        bbox: Some(c.bbox.clone()),
        from: c.from.clone(),
        to: c.to.clone(),
        referenced: c.referenced,
        ..Default::default()
    };
    let tags = validate_search(&q)?;
    let at = state.now();
    let spatial = crate::spatial::Filters::parse_at(&q, &state.config.search, at)
        .map_err(|e| ApiError::bad(e.to_string()))?;
    let cell = 360.0 / f64::from(1u32 << (u32::from(c.zoom) + 2));
    let view = spatial.bbox.as_ref().expect("bbox given").0;
    let width = if view[0] > view[2] {
        view[2] + 360.0 - view[0]
    } else {
        view[2] - view[0]
    };
    let cells_in_view = ((width / cell).ceil() + 1.0) * (((view[3] - view[1]) / cell).ceil() + 1.0);
    let most = state.config.search.map_cluster_cells;
    if cells_in_view > most as f64 {
        return Err(ApiError::bad(format!(
            "the view spans more than {most} cells at this zoom: zoom in or narrow bbox"
        )));
    }
    if !state.config.nexus_reach_set && q.viewer.is_some() && q.reach.as_deref() == Some("wot_2") {
        return Err(ApiError(
            StatusCode::NOT_IMPLEMENTED,
            "wot_2 is not supported: the Nexus this instance reads serves no reach set".into(),
        ));
    }
    // One at a time per few: a cheap request must not hold every connection; and bounded in
    // time, the view too broad for its filter is a 503. The turn comes before the reach read: a
    // count with none reads nothing from Nexus either, and gets its reach units back
    // ([`map_cost`]).
    let Some(_turn) = map_turn(client.map(|axum::Extension(ClientAddr(ip))| ip)) else {
        // Why: every turn taken, or this client holding its share.
        let reason = if MAP_TURNS.available_permits() == 0 {
            "turns"
        } else {
            "share"
        };
        crate::telemetry::map_clusters_busy(reason);
        return Ok(not_run(
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "map clusters are busy; retry in a moment".into(),
            )
            .into_response(),
        ));
    };
    let reach =
        match (&q.viewer, &q.reach) {
            (Some(viewer), Some(kind)) => {
                let deadline = state.nexus.reach_deadline();
                Some(state.nexus.reach_by(viewer, kind, deadline).await.map_err(|e| {
                tracing::warn!(error=%crate::resolver::log_error(&e),"reach unavailable");
                ApiError(StatusCode::BAD_GATEWAY, "Nexus reach unavailable".into())
            })?)
            }
            _ => None,
        };
    let labelled: Vec<String> = crate::catalogue::join::joinable(&state.config.catalogues)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let catalogues: Vec<String> = state
        .config
        .catalogues
        .enabled_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    // Cards are counted from the per-cell totals at zoom 12 and below (`catalogue_map_cell`),
    // unless a filter needs each card's labels; above it, card by card.
    let cards = !catalogues.is_empty() && catalogue_cards_allowed(&q, None);
    let from_cells = cards && c.zoom <= MAP_CELL_ZOOM && tags.is_empty();
    let boxes = spatial.bbox.as_ref().expect("bbox given").split();
    let push_boxes = |sql: &mut QueryBuilder<'_, Postgres>, column: &str| {
        sql.push(" AND (");
        for (i, b) in boxes.iter().enumerate() {
            if i > 0 {
                sql.push(" OR ");
            }
            sql.push(format!("{column} && ST_MakeEnvelope("));
            for (j, n) in b.iter().enumerate() {
                if j > 0 {
                    sql.push(",");
                }
                sql.push_bind(*n);
            }
            sql.push(",4326)");
        }
        sql.push(")");
    };
    // A point on the last edge (latitude 90, longitude 180) is in the last cell.
    let (most_x, most_y) = ((4i64 << c.zoom) - 1, (2i64 << c.zoom) - 1);
    let mut sql = QueryBuilder::<Postgres>::new("SELECT least(floor((x+180)/");
    sql.push_bind(cell)
        .push(")::bigint,")
        .push_bind(most_x)
        .push(") AS cx,least(floor((y+90)/")
        .push_bind(cell)
        .push(")::bigint,")
        .push_bind(most_y)
        .push(") AS cy,sum(n)::bigint AS n,sum(x*n)/sum(n) AS x,sum(y*n)/sum(n) AS y FROM (");
    // Referenced units with a point (places, events, located posts), as search lists them.
    sql.push("SELECT ST_X(r.point) AS x,ST_Y(r.point) AS y,1 AS n FROM search_unit r WHERE r.point IS NOT NULL AND r.status<>'missing'");
    spatial.apply(&mut sql);
    if let Some(types) = &q.type_name {
        sql.push(" AND r.type_path && ")
            .push_bind(search_types("type", types, SEARCH_TYPES_MAX)?);
    }
    if let Some(types) = &q.exclude_type {
        sql.push(" AND r.type IS NOT NULL AND NOT coalesce(r.type_path && ")
            .push_bind(search_types(
                "exclude_type",
                types,
                SEARCH_EXCLUDED_TYPES_MAX,
            )?)
            .push(",false)");
    }
    push_referenced(&mut sql, "r", &q, &reach, false);
    push_tags_or_labels(&mut sql, "r", &q, &reach, &tags, &labelled, false);
    // A job posting past its end is closed: search leaves it out, and so does its cell.
    sql.push(" AND NOT coalesce(r.type_path @> ARRAY['JobPosting'] AND r.end_at<=")
        .push_bind(at)
        .push(",false)");
    // A unit that is a counted card's own link counts once, as the card: on both paths it is
    // left out when its card passes the cards' filters (card by card, the view too).
    let card_types = match &q.type_name {
        Some(t) => Some(model::subtypes(&search_types("type", t, SEARCH_TYPES_MAX)?)),
        None => None,
    };
    let card_excluded = match &q.exclude_type {
        Some(t) => Some(model::subtypes(&search_types(
            "exclude_type",
            t,
            SEARCH_EXCLUDED_TYPES_MAX,
        )?)),
        None => None,
    };
    let push_card_filters = |sql: &mut QueryBuilder<'_, Postgres>, column: &str| {
        if let Some(types) = &card_types {
            sql.push(format!(" AND {column}=ANY("))
                .push_bind(types.clone())
                .push(")");
        }
        if let Some(types) = &card_excluded {
            sql.push(format!(" AND NOT {column}=ANY("))
                .push_bind(types.clone())
                .push(")");
        }
    };
    if cards {
        sql.push(" AND NOT EXISTS (SELECT 1 FROM catalogue_card x WHERE x.uri=r.uri AND x.catalogue=ANY(")
            .push_bind(catalogues.clone())
            .push(") AND x.point IS NOT NULL");
        push_card_filters(&mut sql, "x.type");
        if !from_cells {
            push_boxes(&mut sql, "x.point");
            if !tags.is_empty() {
                sql.push(if q.match_mode.as_deref() == Some("all") {
                    " AND x.labels@>"
                } else {
                    " AND x.labels&&"
                })
                .push_bind(tags.clone());
            }
        }
        sql.push(")");
    }
    if from_cells {
        // The coarsest level of totals whose cells fit in the view's own (zoom 4, 6, 8, 10 or
        // 12): from zoom 5 a view's cell adds up at most 2 x 2 of them.
        let level: u8 = match c.zoom {
            0..=4 => 4,
            5..=6 => 6,
            7..=8 => 8,
            9..=10 => 10,
            _ => 12,
        };
        let fine = 360.0 / f64::from(4u32 << level);
        sql.push(" UNION ALL SELECT m.sum_lon/m.cards,m.sum_lat/m.cards,m.cards FROM catalogue_map_cell m WHERE m.level=")
            .push_bind(i16::from(level))
            .push(" AND m.cards>0 AND m.catalogue=ANY(")
            .push_bind(catalogues.clone())
            .push(") AND (");
        for (i, b) in boxes.iter().enumerate() {
            if i > 0 {
                sql.push(" OR ");
            }
            let index = |v: f64, shift: f64| ((v + shift) / fine).floor() as i64;
            sql.push("(m.cx BETWEEN ")
                .push_bind(index(b[0], 180.0))
                .push(" AND ")
                .push_bind(index(b[2], 180.0))
                .push(" AND m.cy BETWEEN ")
                .push_bind(index(b[1], 90.0))
                .push(" AND ")
                .push_bind(index(b[3], 90.0))
                .push(")");
        }
        sql.push(")");
        push_card_filters(&mut sql, "m.type");
    } else if cards {
        // Catalogue cards with a point, where search lists them, one by one.
        push_cluster_cards(
            &mut sql,
            &catalogues,
            &boxes,
            card_types.as_ref(),
            card_excluded.as_ref(),
            &tags,
            q.match_mode.as_deref() == Some("all"),
        );
    }
    sql.push(") p GROUP BY 1,2 ORDER BY n DESC,cx,cy LIMIT ")
        .push_bind(cells_in_view as i64 + 1024);
    let mut tx = state.pool.begin().await?;
    sqlx::query(&format!(
        "SET LOCAL statement_timeout = {}",
        state.config.search.map_cluster_timeout_ms
    ))
    .execute(&mut *tx)
    .await?;
    let rows = match sql.build().fetch_all(&mut *tx).await {
        Ok(rows) => rows,
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("57014") => {
            crate::telemetry::map_clusters_busy("timeout");
            return Err(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "the view is too large for this filter: zoom in".into(),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    tx.commit().await?;
    // The cell's search: these filters, with the cell as its bbox.
    let mut base = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in [
        ("type", &c.type_name),
        ("exclude_type", &c.exclude_type),
        ("tags", &c.tags),
        ("match", &c.match_mode),
        ("author", &c.author),
        ("reach", &c.reach),
        ("viewer", &c.viewer),
        ("from", &c.from),
        ("to", &c.to),
    ] {
        if let Some(value) = value {
            base.append_pair(key, value);
        }
    }
    if let Some(referenced) = c.referenced {
        base.append_pair("referenced", if referenced { "true" } else { "false" });
    }
    let rest = base.finish();
    let mut total = 0;
    let mut clusters = Vec::with_capacity(rows.len());
    for row in rows {
        let (cx, cy, n, x, y): (i64, i64, i64, f64, f64) = (
            row.try_get(0)?,
            row.try_get(1)?,
            row.try_get(2)?,
            row.try_get(3)?,
            row.try_get(4)?,
        );
        total += n;
        let round = |v: f64| (v * 1e7).round() / 1e7;
        let bbox = [
            round((cx as f64 * cell - 180.0).max(-180.0)),
            round((cy as f64 * cell - 90.0).max(-90.0)),
            round(((cx + 1) as f64 * cell - 180.0).min(180.0)),
            round(((cy + 1) as f64 * cell - 90.0).min(90.0)),
        ];
        let mut search = url::form_urlencoded::Serializer::new(String::new());
        search.append_pair("bbox", &bbox.map(|v| v.to_string()).join(","));
        let mut search = search.finish();
        if !rest.is_empty() {
            search.push('&');
            search.push_str(&rest);
        }
        clusters.push(MapCluster {
            bbox,
            count: n,
            point: model::Point { lat: y, lon: x },
            search: format!("/v1/search?{search}"),
        });
    }
    Ok(Json(MapClusters {
        zoom: c.zoom,
        cell_degrees: cell,
        total,
        clusters,
    })
    .into_response())
}
/// The place rules on a read, with the OSM catalogue on (`catalogue::osm::rules`): a map link
/// and the one imported place of its name within 50 m list each other as maybe the same (in
/// `maybe_same` and, with the link's references, in `also_on`); a deleted OSM object lists the one
/// imported place of its name and category within 50 m of where it was; a place renamed to an
/// unrelated name lists what it was (`replaced`). Nothing changes with the catalogue off.
async fn place_hints(
    pool: &PgPool,
    config: &Config,
    detail: &mut ResourceDetail,
) -> Result<(), ApiError> {
    use crate::catalogue::osm::rules;
    // Only places, with the catalogue on and holding cards.
    if !config.catalogues.enabled(crate::catalogue::Catalogue::Osm)
        || !detail.card.type_path.iter().any(|t| t == "Place")
        || !rules::imported(pool).await?
    {
        return Ok(());
    }
    let card = &mut detail.card;
    let stored = rules::stored(pool, &card.id).await?;
    let object = match &stored {
        Some(s) => s.osm_type.clone().zip(s.osm_id),
        None => crate::links::osm::parse_id(&card.uri).map(|o| (o.osm_type, o.id)),
    };
    let mut maybe: Vec<SameEvent> = vec![];
    let mut also: Vec<AlsoOn> = vec![];
    let place_link = |id: String, uri: String, site: Option<String>, refs: Vec<String>| AlsoOn {
        id: Some(id),
        uri,
        refs,
        site,
        derived: false,
        via: None,
        kind: Some("maybe".into()),
        at: None,
        embed: None,
    };
    if let Some((osm_type, osm_id)) = object {
        if card.status == "ok" {
            if let (Some(point), Some(name)) = (&card.point, &card.name) {
                // The map links that name this place, each with this place as its one match.
                let source_id = format!("{osm_type}/{osm_id}");
                let places = rules::places_near(pool, point.lat, point.lon).await?;
                let me = places.iter().find(|p| p.source_id == source_id);
                let links: Vec<_> = rules::links_near(pool, point.lat, point.lon)
                    .await?
                    .into_iter()
                    .take(rules::LINKS_CHECKED)
                    .collect();
                // A link joined exactly (an exact place key) is no "maybe".
                let exact = rules::exactly_placed(
                    pool,
                    &links.iter().map(|l| l.id.clone()).collect::<Vec<_>>(),
                )
                .await?;
                for link in links.into_iter().filter(|l| !exact.contains(&l.id)) {
                    let named = me.map_or_else(
                        || {
                            crate::catalogue::osm::place::folded(&link.name)
                                == crate::catalogue::osm::place::folded(name)
                        },
                        |me| me.named(&link.name),
                    );
                    if !named {
                        continue;
                    }
                    let around = rules::places_near(pool, link.lat, link.lon).await?;
                    if rules::the_one(&around, &link.name).map(|p| p.source_id.as_str())
                        != Some(source_id.as_str())
                    {
                        continue;
                    }
                    maybe.push(SameEvent {
                        id: link.id.clone(),
                        uri: link.uri.clone(),
                        site: link.site.clone(),
                        start: None,
                        score: 1.0,
                    });
                    let refs = if link.referenced {
                        vec![link.uri.clone()]
                    } else {
                        vec![]
                    };
                    also.push(place_link(link.id, link.uri, link.site, refs));
                }
            }
            let renames = rules::renames(pool, &osm_type, osm_id).await?;
            if !renames.is_empty() {
                let mut replaced = vec![];
                for r in renames {
                    replaced.push(Replaced {
                        references: rules::references_before(pool, &card.id, r.changed_at).await?,
                        name: r.old_name,
                        category: r.old_category,
                        until: r.changed_at,
                    });
                }
                detail.details.replaced = Some(replaced);
            }
        } else if card.status == "missing" {
            // Deleted: the one imported place of its name and category where it was.
            if let Some((name, category, lat, lon)) =
                rules::last_place(pool, &osm_type, osm_id).await?
            {
                let own = format!("{osm_type}/{osm_id}");
                let around: Vec<_> = rules::places_near(pool, lat, lon)
                    .await?
                    .into_iter()
                    .filter(|p| {
                        p.source_id != own && p.category.as_deref() == Some(category.as_str())
                    })
                    .collect();
                if let Some(p) = rules::the_one(&around, &name) {
                    if let Ok((id, uri, _)) = model::identity(&p.uri) {
                        maybe.push(SameEvent {
                            id,
                            uri,
                            site: Some("OpenStreetMap".into()),
                            start: None,
                            score: 1.0,
                        });
                    }
                }
            }
        }
    } else if stored.as_ref().is_some_and(|s| {
        s.status == "ok"
            && s.location_source.as_deref() == Some("uri")
            && s.source
                .as_deref()
                .is_some_and(|src| rules::MAP_LINK_SOURCES.contains(&src))
    }) {
        // A map link: the one imported place of its name within 50 m, unless it is joined
        // exactly already (an exact place key: a Wikidata item, an OSM object).
        let exact = !rules::exactly_placed(pool, std::slice::from_ref(&card.id))
            .await?
            .is_empty();
        if let (Some(point), Some(name), false) = (&card.point, &card.name, exact) {
            if rules::place_name(name) {
                let around = rules::places_near(pool, point.lat, point.lon).await?;
                if let Some(p) = rules::the_one(&around, name) {
                    if let Ok((id, uri, _)) = model::identity(&p.uri) {
                        maybe.push(SameEvent {
                            id: id.clone(),
                            uri: uri.clone(),
                            site: Some("OpenStreetMap".into()),
                            start: None,
                            score: 1.0,
                        });
                        also.push(place_link(id, uri, Some("OpenStreetMap".into()), vec![]));
                    }
                }
            }
        }
    }
    // A place the card already joins exactly (the group's members in `also_on`, an exact
    // Wikidata join among them) is no "maybe": only places not listed yet are added, each once.
    let mut known: std::collections::HashSet<String> = card
        .also_on
        .iter()
        .flat_map(|a| a.id.iter().cloned().chain(std::iter::once(a.uri.clone())))
        .collect();
    known.extend(
        card.maybe_same
            .iter()
            .flatten()
            .flat_map(|m| [m.id.clone(), m.uri.clone()]),
    );
    let new = |id: &str, uri: &str, known: &std::collections::HashSet<String>| {
        !known.contains(id) && !known.contains(uri)
    };
    maybe.retain(|m| new(&m.id, &m.uri, &known));
    also.retain(|a| new(a.id.as_deref().unwrap_or_default(), &a.uri, &known));
    let mut seen = std::collections::HashSet::new();
    also.retain(|a| seen.insert(a.uri.clone()));
    let mut seen = std::collections::HashSet::new();
    maybe.retain(|m| seen.insert(m.uri.clone()));
    if maybe.is_empty() && also.is_empty() {
        return Ok(());
    }
    if !maybe.is_empty() {
        card.maybe_same.get_or_insert_with(Vec::new).extend(maybe);
    }
    card.also_on.extend(also);
    crate::suppression::strip(pool, std::iter::once(card)).await
}
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct ByUri {
    /// The link as referenced: normalised like every URI, and an alias answers with its root.
    pub uri: String,
}
/// One link's card by its URI, as `POST /v1/resources/lookup` answers for it: a link Pinakes
/// does not know is a 404 and is not fetched (`POST /v1/resolve` resolves it).
#[utoipa::path(get,tag="Previews",path="/v1/resources/by-uri",params(ByUri),responses((status=200,body=ResourceDetail,description="The card"),(status=304,description="ETag unchanged"),(status=400,description="Invalid URI"),(status=404,description="Unknown link; nothing is fetched"),(status=451,description="The item was taken down on this instance")))]
pub async fn by_uri(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ByUri>,
) -> Response {
    let mut response = read_by_uri(&state, &headers, &q).await.into_response();
    if crate::capability::is_capability(&q.uri) {
        keep_uncached(&mut response);
    }
    response
}
async fn read_by_uri(
    state: &AppState,
    headers: &HeaderMap,
    q: &ByUri,
) -> Result<Response, ApiError> {
    let id = model::identity(&q.uri)
        .map_err(|e| ApiError::bad(e.to_string()))?
        .0;
    crate::suppression::refuse_uri(&state.pool, &q.uri).await?;
    let images = state.images.as_ref();
    let mut detail = read(&state.pool, images, &id, &state.config).await?;
    let root = static_root_id(&q.uri);
    if detail.is_none() {
        if let Some(root) = &root {
            detail = read(&state.pool, images, root, &state.config).await?;
        }
    }
    match &detail {
        Some(detail) => opened(state, detail).await,
        // A catalogue card nobody shared, by its own link or the link's root.
        None => {
            detail = read_unshared(&state.pool, images, &id, &state.config).await?;
            if detail.is_none() {
                if let Some(root) = &root {
                    detail = read_unshared(&state.pool, images, root, &state.config).await?;
                }
            }
        }
    }
    let mut detail =
        detail.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "link not known".into()))?;
    place_hints(&state.pool, &state.config, &mut detail).await?;
    tagged(headers, &detail)
}
/// No cache keeps the answer: its request's own address holds a credential, and a cache keeps the
/// address with it.
fn keep_uncached(response: &mut Response) {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
}
/// The ID of `uri`'s root by the static alias rule (`alias::root`: tracking parameters, a DOI
/// or ISBN link, a service's other URL forms), when it has one: what a read of a spelling this
/// instance holds neither as a card nor as an alias answers with. Computed from the URI alone:
/// nothing is fetched or written.
fn static_root_id(uri: &str) -> Option<String> {
    let alias = crate::alias::root(uri)?;
    model::identity(&alias.root).ok().map(|(id, _, _)| id)
}
#[utoipa::path(post,tag="Previews",path="/v1/resources/lookup",operation_id="lookup_resources",request_body=LookupRequest,responses((status=200,body=Vec<Card>,description="The known cards, in request order"),(status=400,description="Exactly one list of 1–500 IDs or URIs"),(status=429,description="Over the per-client budget: a lookup costs one unit for each started 50 entries"),(status=503,description="No turn of `limits.search_plain_reads` within `limits.search_heavy_wait_ms`, or its client runs half of them while others wait",headers(("Retry-After"=u64,description="Seconds to wait before asking again: 1")))))]
pub async fn lookup(
    State(state): State<AppState>,
    client: Option<axum::Extension<ClientAddr>>,
    Json(body): Json<LookupRequest>,
) -> Result<Response, ApiError> {
    // The count first: no entry is checked or normalised for a request over the cap.
    let entries = match (&body.ids, &body.uris) {
        (Some(ids), None) => ids.len(),
        (None, Some(uris)) => uris.len(),
        _ => return Err(ApiError::bad("supply exactly one of ids or uris")),
    };
    if !(1..=500).contains(&entries) {
        return Err(ApiError::bad("lookup requires 1–500 entries"));
    }
    let (mut ids, uris) = match (body.ids, body.uris) {
        (Some(ids), _) => {
            if ids.iter().any(|s| !model::valid_id(s)) {
                return Err(ApiError::bad("invalid resource ID"));
            }
            (ids, None)
        }
        (None, uris) => {
            let uris = uris.unwrap_or_default();
            let ids = uris
                .iter()
                .map(|s| {
                    model::identity(s)
                        .map(|v| v.0)
                        .map_err(|e| ApiError::bad(e.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            (ids, Some(uris))
        }
    };
    // Every read below runs under the lookup's turn (held to the end: a binding, not `_`).
    let _turn = match lookup_turn(&state, client.map(|c| c.0 .0), entries).await {
        Ok(turn) => turn,
        Err(answer) => return Ok(*answer),
    };
    if let Some(uris) = uris {
        // A spelling held neither as a card nor as an alias reads as its static root.
        let held: Vec<String> = sqlx::query_scalar("SELECT w.id FROM unnest($1::text[]) w(id) WHERE EXISTS(SELECT 1 FROM resource r WHERE r.id=w.id) OR EXISTS(SELECT 1 FROM resource_alias a WHERE a.alias_id=w.id)").bind(&ids).fetch_all(&state.pool).await?;
        let held: std::collections::HashSet<String> = held.into_iter().collect();
        for (id, uri) in ids.iter_mut().zip(&uris) {
            if !held.contains(id) {
                if let Some(root) = static_root_id(uri) {
                    *id = root;
                }
            }
        }
    }
    // An item that is down is left out as an unknown one is.
    let ids = crate::suppression::shown(&state.pool, ids).await?;
    // Only the first entries move up the refresh queue, so one lookup can't put 500 in front.
    let expedited = &ids[..ids.len().min(LOOKUP_EXPEDITED)];
    let roots: Vec<String> = sqlx::query_scalar("SELECT coalesce(a.root_id,w.id) FROM unnest($1::text[]) w(id) LEFT JOIN resource_alias a ON a.alias_id=w.id").bind(expedited).fetch_all(&state.pool).await?;
    store::expedite(&state.pool, &roots).await?;
    state.wake.notify_waiters();
    let rows:Vec<(i64,Value)>=sqlx::query_as(&[
            "SELECT wanted.n,to_jsonb(r)||jsonb_build_object('group',CASE WHEN $2 THEN group_hint(r.id) END,'maybe_same',",
            &maybe_same_sql("r.id", "r.type_path", 3, "$3", "$4"),
            ",'also_on',also_on(r.id,r.id,8,$2)) FROM unnest($1::text[]) WITH ORDINALITY AS wanted(id,n) LEFT JOIN resource_alias a ON a.alias_id=wanted.id JOIN resource_document r ON r.id=coalesce(a.root_id,wanted.id) WHERE NOT r.suppressed ORDER BY wanted.n",
        ]
        .concat()).bind(&ids).bind(state.config.groups.enabled).bind(same_event(&state.config)).bind(same_recording(&state.config)).fetch_all(&state.pool).await?;
    let found: std::collections::HashSet<i64> = rows.iter().map(|(n, _)| *n).collect();
    let mut cards = rows
        .iter()
        .map(|(n, value)| Ok((*n, card(value)?)))
        .collect::<Result<Vec<_>, ApiError>>()?;
    enrichment::show(
        &state.pool,
        &state.config,
        state.images.as_ref(),
        &mut cards.iter_mut().map(|(_, card)| card).collect::<Vec<_>>(),
        &Default::default(),
        LINKS_LISTED,
    )
    .await;
    with_refs(&state.pool, cards.iter_mut().map(|(_, card)| card)).await?;
    // A catalogue card nobody shared answers as `by-uri` and `/v1/resources/{id}` answer it, in
    // its place (nothing is stored), with a lookup card's caps; at most LOOKUP_UNSHARED of them
    // (the rest are skipped as unknown entries are); with no catalogue on, nothing is read for
    // them.
    let missed: Vec<(i64, &String)> = (1..)
        .zip(&ids)
        .filter(|(n, _)| !found.contains(n))
        .collect();
    if !missed.is_empty() && !crate::catalogue::join::joinable(&state.config.catalogues).is_empty()
    {
        // The misses that are a card's own link, in one read; only those are built.
        let wanted: Vec<String> = missed.iter().map(|(_, id)| format!("url:{id}")).collect();
        let mut tx = crate::catalogue::store::key_reads(&state.pool).await?;
        let held: std::collections::HashSet<String> = sqlx::query_scalar(
            "SELECT substr(k,5) FROM unnest($1::text[]) k WHERE EXISTS(SELECT 1 FROM (SELECT x.catalogue FROM catalogue_card x WHERE x.keys @> ARRAY[k] OFFSET 0) c WHERE c.catalogue=ANY($2))",
        )
        .bind(&wanted)
        .bind(crate::catalogue::join::joinable(&state.config.catalogues))
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        tx.commit().await?;
        let mut read = 0;
        for (n, id) in missed {
            if read == LOOKUP_UNSHARED || !held.contains(id.as_str()) {
                continue;
            }
            read += 1;
            if let Some(detail) =
                read_unshared_with(&state.pool, state.images.as_ref(), id, &state.config, true)
                    .await?
            {
                // A lookup card shows no facts, nor their credits.
                let mut card = detail.card;
                card.credits.retain(|c| {
                    !matches!(
                        c.field,
                        model::CreditField::Genre | model::CreditField::Rating
                    )
                });
                cards.push((n, card));
            }
        }
    }
    cards.sort_by_key(|(n, _)| *n);
    let mut cards: Vec<Card> = cards.into_iter().map(|(_, card)| card).collect();
    shown(cards.iter_mut(), &state.config);
    Ok(Json(cards).into_response())
}
#[utoipa::path(post,tag="Previews",path="/v1/resolve",request_body=ResolveRequest,responses((status=200,body=ResourceDetail,description="The card"),(status=202,body=ResourceDetail,description="Queued; poll resource by ID",headers(("Retry-After"=u64,description="Seconds until the next attempt, when it is put off (a missing answer waiting for the fetch that confirms it); absent while the job is queued or running"))),(status=400,description="Unsupported URI, disabled resolver, or a link that carries a credential"),(status=451,description="The item was taken down on this instance; nothing is fetched"),(status=429,description="Preview rate limit"),(status=503,description="The instance's new previews for this hour are taken; nothing was stored",headers(("Retry-After"=u64,description="Seconds until a new preview can be taken")))))]
pub async fn resolve(
    State(state): State<AppState>,
    ClientAddr(client): ClientAddr,
    Json(body): Json<ResolveRequest>,
) -> Result<Response, ApiError> {
    let (id, uri, _) = model::identity(&body.uri).map_err(|e| ApiError::bad(e.to_string()))?;
    // A link that carries a credential is never previewed, stored or logged; a card someone's
    // post made is still read by its URI.
    if crate::capability::is_capability(&body.uri) || crate::capability::is_capability(&uri) {
        tracing::info!(
            host = %crate::resolver::log_host(&uri),
            "a link that carries a credential is not previewed"
        );
        return Err(ApiError::bad(
            "this link carries a credential; it is not previewed",
        ));
    }
    // An alias is never fetched: the root's route decides, and spellings that fold to one
    // target share one per-URI preview budget.
    let target = crate::alias::root(&uri).map_or_else(|| uri.clone(), |a| a.root);
    crate::resolver::admit(&target, &state.config).map_err(ApiError::bad)?;
    let (target_id, _, _) = model::identity(&target).map_err(|e| ApiError::bad(e.to_string()))?;
    state.preview_budget(client, &target_id).await?;
    // An item that is down is neither stored nor fetched.
    crate::suppression::refuse_uri(&state.pool, &uri).await?;
    // A link the instance does not know yet takes a place in its hour of new previews; when the
    // hour is full, nothing is stored. Two first requests for one link at once may both take one.
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM resource WHERE id=$1) OR EXISTS(SELECT 1 FROM resource_alias WHERE alias_id=$1)",
    )
    .bind(&id)
    .fetch_one(&state.pool)
    .await?;
    let slot = if known {
        None
    } else {
        match state.reserve_preview(client) {
            Ok(slot) => Some(slot),
            Err((status, seconds)) => {
                let (limit, message) = if status == StatusCode::TOO_MANY_REQUESTS {
                    (
                        "client",
                        "new preview limit for this client reached, try again later",
                    )
                } else {
                    ("instance", "preview capacity reached, try again later")
                };
                state
                    .metrics
                    .preview_refused
                    .with_label_values(&[limit])
                    .inc();
                let mut response = ApiError(status, message.into()).into_response();
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, header::HeaderValue::from(seconds));
                return Ok(response);
            }
        }
    };
    let (_, created) = store::ensure_resource_created(&state.pool, &uri).await?;
    // Stored by this request: the place stays taken for the hour. A request that found the link
    // just stored by another gives its place back.
    if let Some(slot) = slot.filter(|_| created) {
        slot.keep();
    }
    let id = crate::alias::resolve_id(&state.pool, &id).await?;
    // A link a catalogue card holds gets its card from it at once: the wait below finds it.
    crate::catalogue::join::referenced(&state.pool, &state.config.queue, std::slice::from_ref(&id))
        .await;
    store::expedite(&state.pool, std::slice::from_ref(&id)).await?;
    state.wake.notify_waiters();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let expired = || ApiError(StatusCode::NOT_FOUND, "resource expired".into());
    loop {
        // While the card is pending only its status is read, at the row `read` answers with (an
        // alias's root). The card itself is read once it has left pending or the wait is over,
        // and that read decides the answer.
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM resource WHERE id=coalesce((SELECT root_id FROM resource_alias WHERE alias_id=$1),$1)")
            .bind(&id)
            .fetch_optional(&state.pool)
            .await?;
        if status.ok_or_else(expired)? == "pending" && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        let resource = read(&state.pool, state.images.as_ref(), &id, &state.config)
            .await?
            .ok_or_else(expired)?;
        if resource.card.status != "pending" {
            return Ok((StatusCode::OK, Json(resource)).into_response());
        }
        if tokio::time::Instant::now() >= deadline {
            // Put off until a later attempt (a missing answer waiting for the fetch that
            // confirms it, say): when to ask again. A job still queued or running has none.
            let wait: Option<i64> = sqlx::query_scalar("SELECT ceil(extract(epoch FROM next_attempt_at-now()))::int8 FROM resource WHERE id=$1 AND next_attempt_at>now()+interval '1 second' AND (lease_until IS NULL OR lease_until<now())")
                .bind(&id)
                .fetch_optional(&state.pool)
                .await?;
            let mut response = (StatusCode::ACCEPTED, Json(resource)).into_response();
            if let Some(seconds) = wait {
                response.headers_mut().insert(
                    header::RETRY_AFTER,
                    header::HeaderValue::from(seconds.clamp(1, 86_400)),
                );
            }
            return Ok(response);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// What a client needs: the version, the User-Agent this instance sends, what it resolves, the
/// limits a client must respect, and the licence of the OSM-derived values its cards carry.
#[derive(Serialize, ToSchema)]
pub struct Info {
    pub version: String,
    /// The shape of the cards this instance returns: 2, one flat object per card (docs/api.md).
    pub api_shape: u8,
    /// The User-Agent this instance's requests to other services carry: its version and the
    /// operator's contact (`http.contact`), when set.
    pub user_agent: String,
    /// The kinds of links this instance resolves: its routes and card kinds that are on.
    pub resolves: Vec<String>,
    /// The version of the URI-only spelling rules, tracking parameters and identifier pages
    /// (docs/api.md, Spelling vectors, Identifier pages): the first 16 hex characters of the
    /// BLAKE3 hash of `data/spellings.json`, the parameters, vectors and pages this build answers
    /// exactly. It changes with every change to that file.
    #[schema(example = "3f9a0c1d2e4b5a69")]
    pub spelling_rules: String,
    pub limits: InfoLimits,
    pub osm_licence: OsmLicence,
    /// What a client must show while it shows values from these services, each the
    /// `credits[].provider` of the values it gave: the service's notice, verbatim, and its logo
    /// (less prominent than the client's own marks). Listed while this instance uses the
    /// service, and after, while a stored card still holds one of its values; absent when none
    /// is.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attributions: Vec<InfoAttribution>,
    /// Every catalogue this build imports, and whether it is on here (`[catalogues]` and its
    /// own `enabled`): the cards of one that is on are searchable.
    pub catalogues: Vec<InfoCatalogue>,
}
#[derive(Serialize, ToSchema)]
pub struct InfoCatalogue {
    #[schema(example = "gleif")]
    pub name: String,
    pub enabled: bool,
}
#[derive(Serialize, ToSchema)]
pub struct InfoAttribution {
    /// The `credits[].provider` of the service's values (`tmdb`).
    #[schema(example = "tmdb")]
    pub provider: String,
    #[schema(example = "This product uses the TMDB API but is not endorsed or certified by TMDB.")]
    pub notice: String,
    /// The service's logo, an `https:` URL.
    pub logo: String,
    /// The service's site, to link the logo or the notice to.
    #[schema(example = "https://www.themoviedb.org")]
    pub url: String,
}
#[derive(Serialize, ToSchema)]
pub struct InfoLimits {
    /// IDs or URIs in one `POST /v1/resources/lookup`.
    pub lookup: usize,
    /// Resource IDs or URIs in one `POST /v1/changes/lookup`.
    pub change_lookup: usize,
    /// Feed IDs or URIs in one `POST /v1/occurrences/lookup`.
    pub occurrence_lookup: usize,
    /// The largest `limit` of one search page.
    pub search_page: usize,
    /// `related`: the taggers sampled, the authors of the resource's most recent tags, at most this many…
    pub related_taggers: usize,
    /// …and how far back their references count without `window` (days)…
    pub related_window_days: u32,
    /// …at most this many of each tagger's references (their most recent)…
    pub related_refs_per_tagger: usize,
    /// …and a row needs at least this many shared taggers (its group's, when collapsed).
    pub related_min_shared: usize,
    /// `related`: the taggers are drawn from the resource's most recent tags, at most this many…
    pub related_tag_sample: usize,
    /// …on each of at most this many of its links (its group's members and their aliases), the
    /// ones with the newest tags.
    pub related_seed_links: usize,
    /// `collapse=group`: references counted per member to pick a group's row.
    pub collapse_refs_per_member: usize,
    /// Requests per minute per client address, every public route together.
    pub requests_per_minute: usize,
    /// `POST /v1/resolve` requests per minute per client address, and per URI.
    pub previews_per_minute: usize,
    pub previews_per_uri_per_minute: usize,
}
#[derive(Serialize, ToSchema)]
pub struct OsmLicence {
    pub licence: String,
    pub attribution: String,
    pub url: String,
    /// The share-alike download: the ODbL derivative database as a daily file.
    pub dump: String,
    /// When the file was last written; `null` before the first.
    pub updated_at: Option<DateTime<Utc>>,
}
fn dump_updated_at(config: &Config) -> Option<DateTime<Utc>> {
    crate::osm_dump::written_at(std::path::Path::new(&config.osm.dump_dir)).map(DateTime::from)
}
#[utoipa::path(get,tag="Service",path="/v1/info",responses((status=200,body=Info,description="The instance information")),description="The version, what this instance resolves and the limits a client must respect. The same path on admin_listen has the operator detail.")]
pub async fn info(State(state): State<AppState>) -> Json<Info> {
    let c = &state.config;
    // A provider's attribution shows while its values may show: while a source that writes them
    // is not switched off (whether or not the worker runs), and after, while a stored card still
    // holds one (until a read or the maintenance pass takes it out).
    let mut attributions = vec![];
    for provider in model::CreditProvider::FROM_FACTS {
        let Some(a) = provider.attribution() else {
            continue;
        };
        let on = crate::also_on::registered().iter().any(|s| {
            s.terms().and_then(|t| t.fills_as) == Some(*provider)
                && !crate::also_on::switched_off(c, s.as_ref())
        });
        if on || shown_providers(&state).await.contains(provider) {
            attributions.push(InfoAttribution {
                provider: provider.name().into(),
                notice: a.notice.into(),
                logo: a.logo.into(),
                url: a.url.into(),
            });
        }
    }
    let mut resolves: Vec<String> = [
        ("web", c.web.enabled),
        ("pubky", c.pubky.enabled),
        ("geo", c.geo.enabled),
        ("osm", c.osm.enabled),
        ("event", c.event.enabled),
        ("calendar", c.event.enabled && c.event.calendars),
    ]
    .into_iter()
    .filter(|(_, on)| *on)
    .map(|(kind, _)| kind.to_owned())
    .collect();
    resolves.extend(
        crate::resolver::cards::KINDS
            .iter()
            .filter(|kind| c.cards.resolver(kind).enabled)
            .map(|kind| (*kind).to_owned()),
    );
    Json(Info {
        version: env!("CARGO_PKG_VERSION").into(),
        api_shape: 2,
        user_agent: crate::resolver::egress::user_agent(&c.egress.contact),
        resolves,
        spelling_rules: crate::alias::spelling_rules().into(),
        limits: InfoLimits {
            lookup: 500,
            change_lookup: 500,
            occurrence_lookup: 500,
            search_page: 500,
            related_taggers: c.search.related_taggers,
            related_window_days: c.search.related_window_days,
            related_refs_per_tagger: c.search.related_refs_per_tagger,
            related_min_shared: c.search.related_min_shared,
            related_tag_sample: c.search.related_tag_sample,
            related_seed_links: c.search.related_seed_links,
            collapse_refs_per_member: c.search.collapse_refs_per_member,
            requests_per_minute: c.api.requests_per_minute,
            previews_per_minute: c.preview.requests_per_minute,
            previews_per_uri_per_minute: c.preview.uri_requests_per_minute,
        },
        osm_licence: OsmLicence {
            licence: "ODbL-1.0".into(),
            attribution: crate::resolver::osm::ATTRIBUTION.into(),
            url: "https://opendatacommons.org/licenses/odbl/1-0/".into(),
            dump: "/v1/dumps/osm_place.ndjson.gz".into(),
            updated_at: dump_updated_at(c),
        },
        attributions,
        catalogues: crate::catalogue::Catalogue::ALL
            .into_iter()
            .map(|catalogue| InfoCatalogue {
                name: catalogue.name().into(),
                enabled: c.catalogues.enabled(catalogue),
            })
            .collect(),
    })
}
/// How long [`shown_providers`] keeps its answer.
const SHOWN_SECS: u64 = 60;
/// The providers written from facts whose values some stored card holds: one bounded read per
/// provider (an `EXISTS` over the cards of the types it fills, by the `type_path` index), kept
/// [`SHOWN_SECS`]. A failed read counts every provider as shown: an attribution too many, never
/// one too few.
async fn shown_providers(state: &AppState) -> Vec<model::CreditProvider> {
    let mut cache = state.shown.lock().await;
    if let Some((at, shown)) = &*cache {
        if at.elapsed() < Duration::from_secs(SHOWN_SECS) {
            return shown.clone();
        }
    }
    let mut shown = vec![];
    for provider in model::CreditProvider::FROM_FACTS {
        let held: Result<bool, sqlx::Error> = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM resource WHERE type_path && $1::text[] AND osm_id IS NULL AND EXISTS(SELECT 1 FROM jsonb_array_elements(CASE jsonb_typeof(doc->'credits') WHEN 'array' THEN doc->'credits' ELSE '[]' END) c WHERE c->>'provider'=$2))")
            .bind(provider.filled_types())
            .bind(provider.name())
            .fetch_one(&state.pool)
            .await;
        if held.unwrap_or(true) {
            shown.push(*provider);
        }
    }
    *cache = Some((Instant::now(), shown.clone()));
    shown
}
async fn admin_info(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(full_info(&state).await?))
}
async fn full_info(state: &AppState) -> Result<Value, ApiError> {
    let mut cache = state.info_cache.lock().await;
    if let Some((at, body)) = &*cache {
        if at.elapsed() < Duration::from_secs(15) {
            return Ok(body.clone());
        }
    }
    state.metrics.refresh(&state.pool).await?;
    let sources: Vec<Value> =
        sqlx::query_scalar("SELECT to_jsonb(s) FROM source_state s ORDER BY source")
            .fetch_all(&state.pool)
            .await?;
    let row=sqlx::query("SELECT (SELECT count(*) FROM resource) AS resources,(SELECT count(*) FROM resource_alias) AS aliases,(SELECT count(*) FROM reference) AS references,(SELECT count(*) FROM occurrence) AS occurrences").fetch_one(&state.pool).await?;
    let ingestion:Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('nexus',nexus,'cursor',cursor,'feed_length',feed_length,'lag',greatest(feed_length-cursor,0),'epoch',epoch,'updated_at',updated_at) FROM feed_cursor ORDER BY nexus").fetch_all(&state.pool).await?;
    // Aliases are answered by their roots and have no queue of their own: counted apart.
    let statuses:Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('resolver',resolver,'status',status,'count',count(*),'dead_letter',count(*) FILTER (WHERE dead_letter),'leased',count(*) FILTER (WHERE lease_until>now())) FROM resource r WHERE NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.alias_id=r.id) GROUP BY resolver,status ORDER BY resolver,status").fetch_all(&state.pool).await?;
    let mut body = json!({"groups":state.config.groups,"version":env!("CARGO_PKG_VERSION"),"manifests":crate::adapter::configured(&state.config),"sources":sources,"metrics":state.metrics.summary(),"ingestion":ingestion,"counts":{"resources":row.try_get::<i64,_>("resources")?,"aliases":row.try_get::<i64,_>("aliases")?,"references":row.try_get::<i64,_>("references")?,"occurrences":row.try_get::<i64,_>("occurrences")?},"osm_licence":{"licence":"ODbL-1.0","attribution":crate::resolver::osm::ATTRIBUTION,"url":"https://opendatacommons.org/licenses/odbl/1-0/","dump":"/v1/dumps/osm_place.ndjson.gz","updated_at":dump_updated_at(&state.config)},"resolvers":{"event":{"enabled":state.config.event.enabled,"calendar":state.config.event.calendars,"geocoding":state.config.event.geocoding,"months_back":state.config.event.months_back,"months_forward":state.config.event.months_forward},"geo":{"enabled":state.config.geo.enabled,"network":false},"osm":{"enabled":state.config.osm.enabled,"concurrency":1,"batch_size":50,"requests_per_second":state.config.osm.requests_per_second},"web":{"enabled":state.config.web.enabled,"concurrency":state.config.web.concurrency},"pubky":{"enabled":state.config.pubky.enabled,"concurrency":state.config.pubky.concurrency},"statuses":statuses}});
    for kind in crate::resolver::cards::KINDS {
        let c = state.config.cards.resolver(kind);
        body["resolvers"][kind] = json!({"enabled":c.enabled,"concurrency":c.concurrency,"requests_per_second":c.requests_per_second});
    }
    *cache = Some((Instant::now(), body.clone()));
    Ok(body)
}
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Pinakes",
        version = "0.3.1",
        description = "Pinakes ranks, Nexus hydrates. External resource metadata and search. Every operation carries examples named by their values, covering every kind of card and source; pick one in a dropdown and use Try it out.",
        license(name = "MIT")
    ),
    tags(
        (name = "Previews", description = "Link previews and cards: resolve a pasted link, look up the cards of a page of posts, open one card."),
        (name = "Search", description = "Map viewports, nearby places, events, tag pages, the search box and social reach."),
        (name = "Events", description = "The dates of calendar feeds."),
        (name = "Media", description = "A podcast show's episodes."),
        (name = "Groups", description = "Links to the same thing on several services: a hint on each card, never a merge."),
        (name = "Changes", description = "Freshness: what changed for the links a client keeps."),
        (name = "Service", description = "Version, resolvers, licence and this document."),
        (name = "Licensing", description = "The ODbL share-alike download of the OpenStreetMap-derived data."),
        (name = "Agents", description = "The usage guide for AI agents (also as a skill) and the index that links it and the MCP endpoint, `POST /mcp`, which docs/api.md describes.")
    ),
    paths(
        map_clusters,
        group,
        occurrences::list,
        occurrences::lookup,
        episodes::list,
        collections::list,
        search,
        resource,
        by_uri,
        lookup,
        resolve,
        info,
        suppressions::public_log,
        openapi,
        osm_dump,
        crate::change_api::lookup,
        crate::agents::index,
        crate::agents::llms_txt,
        crate::agents::skill_md
    ),
    components(schemas(
        MapClusters,
        MapCluster,
        Replaced,
        CollapseMode,
        occurrences::OccurrencePage,
        occurrences::OccurrenceLookup,
        crate::episodes::EpisodePage,
        crate::episodes::Episode,
        crate::collections::CollectionPage,
        crate::collections::Collection,
        model::Stream,
        crate::embed::Embed,
        crate::embed::EmbedKind,
        model::Related,
        model::Credit,
        model::CreditField,
        model::CreditProvider,
        crate::change_api::ChangeLine,
        crate::change_api::ChangePage,
        crate::change_api::ChangeLookup,
        model::Point,
        Card,
        GroupRef,
        OccurrenceKey,
        ResourceDetail,
        Details,
        GroupDetail,
        AlsoOn,
        VenueRef,
        SearchResponse,
        LookupRequest,
        ResolveRequest,
        TagFacet,
        TypeFacet,
        HostFacet,
        CategoryFacet,
        Facets,
        OsmDumpLine,
        OsmDumpNotice,
        OsmDumpPlace,
        OsmDumpImportedPlace,
        OsmDumpRename,
        OsmDumpSuccessor,
        OsmDumpRemoved,
        suppressions::PublicLog,
        crate::suppression::PublicLogLine,
        crate::agents::Index,
        crate::agents::IndexLinks
    ))
)]
pub struct ApiDoc;
/// The stored document of a resource, with the internal fields the public card leaves out
/// (`source`, `ttl_secs`, `group_keys`, `attributes`, `warnings`).
pub async fn admin_document(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !model::valid_id(&id) {
        return Err(ApiError::bad("invalid resource ID"));
    }
    sqlx::query_scalar::<_, Value>("SELECT doc FROM resource_document WHERE id=$1")
        .bind(&id)
        .fetch_optional(&state.pool)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "resource not found".into()))
}
/// The public listener's document: exactly the operations `router` serves.
/// Built once: a malformed recipe file fails when the router is built (at startup), not on
/// every `/v1/openapi.json` request.
static PUBLIC_DOCUMENT: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    let mut doc = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serialization");
    // The crate's version, as `/v1/info` names it.
    doc["info"]["version"] = env!("CARGO_PKG_VERSION").into();
    crate::recipes::apply(&mut doc);
    declare_rejections(&mut doc);
    doc
});
/// The document for each setting of the two hints (`[event] same_event_hint`, `[groups]
/// same_recording_hint`), by `events * 2 + recordings`: without the `maybe_same` field when both
/// are off, and without a hint's examples when it is off.
static PUBLIC_DOCUMENTS: std::sync::LazyLock<[Value; 4]> = std::sync::LazyLock::new(|| {
    std::array::from_fn(|n| {
        let mut doc = PUBLIC_DOCUMENT.clone();
        without_hints(&mut doc, n & 2 != 0, n & 1 != 0);
        doc
    })
});
fn without_hints(doc: &mut Value, events: bool, recordings: bool) {
    if !events && !recordings {
        if let Some(schemas) = doc["components"]["schemas"].as_object_mut() {
            schemas.remove("SameEvent");
            for schema in schemas.values_mut() {
                if let Some(properties) = schema["properties"].as_object_mut() {
                    properties.remove("maybe_same");
                }
            }
        }
    }
    // Examples are keyed by recipe name; a hint's are `same-event-…` and `same-recording-…`.
    fn examples(v: &mut Value, events: bool, recordings: bool) {
        match v {
            Value::Object(map) => {
                if let Some(Value::Object(named)) = map.get_mut("examples") {
                    named.retain(|name, _| {
                        (events || !name.starts_with("same-event-"))
                            && (recordings || !name.starts_with("same-recording-"))
                    });
                }
                map.values_mut()
                    .for_each(|v| examples(v, events, recordings));
            }
            Value::Array(items) => items
                .iter_mut()
                .for_each(|v| examples(v, events, recordings)),
            _ => {}
        }
    }
    examples(&mut doc["paths"], events, recordings);
}
/// Every operation that takes a body answers a body it cannot read with an error object
/// (`rejection_without_input`): declared once here for all of them.
fn declare_rejections(doc: &mut Value) {
    let Some(paths) = doc["paths"].as_object_mut() else {
        return;
    };
    for operations in paths.values_mut() {
        for method in ["post", "put"] {
            // `get_mut`, not indexing: indexing a missing key would create the operation.
            let Some(responses) = operations
                .get_mut(method)
                .and_then(|operation| operation.get_mut("responses"))
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            for (status, description) in [
                ("413", "Body over 2 MB"),
                ("415", "Body not JSON"),
                ("422", "Body of another shape than the route takes"),
            ] {
                responses
                    .entry(status)
                    .or_insert_with(|| json!({ "description": description }));
            }
        }
    }
}
/// The public document as an instance with `config` serves it.
pub fn openapi_document_for(config: &Config) -> &'static Value {
    &PUBLIC_DOCUMENTS[usize::from(same_event(config)) * 2 + usize::from(same_recording(config))]
}
pub fn openapi_document() -> Value {
    PUBLIC_DOCUMENT.clone()
}
/// The document as `docs/openapi.json` keeps it: without each official-API source's examples
/// (`resolve-{source}-{n}`), which its page in docs/sources lists, so adding or removing a
/// source leaves the snapshot as it is.
pub fn openapi_snapshot() -> Value {
    let own: std::collections::BTreeSet<String> = crate::recipes::recipes()
        .into_iter()
        .filter(|r| r.source.is_some())
        .map(|r| r.name)
        .collect();
    fn examples(v: &mut Value, own: &std::collections::BTreeSet<String>) {
        match v {
            Value::Object(map) => {
                if let Some(Value::Object(named)) = map.get_mut("examples") {
                    named.retain(|name, _| !own.contains(name));
                }
                map.values_mut().for_each(|v| examples(v, own));
            }
            Value::Array(items) => items.iter_mut().for_each(|v| examples(v, own)),
            _ => {}
        }
    }
    let mut doc = openapi_document();
    examples(&mut doc["paths"], &own);
    doc
}
#[utoipa::path(get,tag="Service",path="/v1/openapi.json",responses((status=200,body=Value,description="This document")))]
async fn openapi(State(state): State<AppState>) -> Json<&'static Value> {
    Json(openapi_document_for(&state.config))
}

#[utoipa::path(get,tag="Licensing",path="/v1/dumps/osm_place.ndjson.gz",responses((status=200,description="The ODbL derivative database, written daily, as a gzip file download. Decompressed it is one JSON object per line: the licence notice first (`OsmDumpNotice`), then one cached OSM object per line (`OsmDumpPlace`), then, while the OpenStreetMap catalogue is on, one imported place per line (`OsmDumpImportedPlace`; an object both cached and imported has a line of each), the earlier names of objects with no imported place (`OsmDumpRename`), the successors found (`OsmDumpSuccessor`) and the named objects an update removed, as their cards last were (`OsmDumpRemoved`). Single byte ranges are served (206)",content_type="application/gzip",headers(("Content-Disposition"=String,description="`attachment; filename=\"osm_place.ndjson.gz\"`"),("ETag"=String),("Last-Modified"=String),("Accept-Ranges"=String,description="`bytes`"))),(status=206,description="The requested byte range of the file",content_type="application/gzip"),(status=304,description="ETag or Last-Modified unchanged"),(status=416,description="Range not satisfiable"),(status=429,description="Over `limits.osm_dump_downloads_per_hour` transfers (200 or 206) to this address in the last hour; HEAD, 304 and 416 are free"),(status=503,description="No dump file written yet; retry later")))]
async fn osm_dump(
    State(state): State<AppState>,
    ClientAddr(client): ClientAddr,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let unavailable = |_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "dump file unreadable".into(),
        )
    };
    let dir = std::path::Path::new(&state.config.osm.dump_dir);
    // The open file stays the one served even if the next write renames another into place.
    let mut file = match tokio::fs::File::open(crate::osm_dump::path(dir)).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "the dump file is not written yet".into(),
            ))
        }
        Err(e) => return Err(unavailable(e)),
    };
    let meta = file.metadata().await.map_err(unavailable)?;
    let (len, modified) = (meta.len(), meta.modified().map_err(unavailable)?);
    let nanos = modified
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let etag = format!("\"{len:x}-{nanos:x}\"");
    let last_modified = httpdate::fmt_http_date(modified);
    let named = |h: &str| {
        h.split(',')
            .any(|v| v.trim() == "*" || v.trim().trim_start_matches("W/") == etag)
    };
    let not_modified = match headers.get(header::IF_NONE_MATCH) {
        Some(v) => v.to_str().is_ok_and(named),
        None => headers
            .get(header::IF_MODIFIED_SINCE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| httpdate::parse_http_date(v).ok())
            .is_some_and(|since| {
                modified
                    .duration_since(since)
                    .map_or(true, |d| d < Duration::from_secs(1))
            }),
    };
    let common = [
        (header::ETAG, etag.clone()),
        (header::LAST_MODIFIED, last_modified.clone()),
        (header::CACHE_CONTROL, "public, max-age=3600".to_owned()),
        (header::ACCEPT_RANGES, "bytes".to_owned()),
    ];
    if not_modified {
        return Ok((StatusCode::NOT_MODIFIED, common).into_response());
    }
    // One range, when If-Range (if any) still names this file; otherwise the whole file.
    let current = headers
        .get(header::IF_RANGE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| v == etag || v == last_modified);
    let range = headers
        .get(header::RANGE)
        .filter(|_| current)
        .and_then(|v| v.to_str().ok())
        .map(|v| byte_range(v, len));
    let (status, start, end) = match range {
        None | Some(Range::Ignored) => (StatusCode::OK, 0, len),
        Some(Range::Bytes(start, end)) => (StatusCode::PARTIAL_CONTENT, start, end),
        Some(Range::Unsatisfiable) => {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            )
                .into_response())
        }
    };
    // Only a transfer counts: not a HEAD, a revalidation or an unsatisfiable range.
    if method != axum::http::Method::HEAD {
        state.download_budget(client).await?;
    }
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(unavailable)?;
    let mut body = file.take(end - start);
    let stream = async_stream::stream! {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match body.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => yield Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(&buf[..n])),
                Err(e) => { yield Err(e); break; }
            }
        }
    };
    let mut response = (status, common, axum::body::Body::from_stream(stream)).into_response();
    let h = response.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/gzip"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        header::HeaderValue::from_static("attachment; filename=\"osm_place.ndjson.gz\""),
    );
    h.insert(header::CONTENT_LENGTH, (end - start).into());
    if status == StatusCode::PARTIAL_CONTENT {
        h.insert(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{len}", end - 1)
                .parse()
                .expect("range header"),
        );
    }
    Ok(response)
}
enum Range {
    /// `[start, end)`.
    Bytes(u64, u64),
    Unsatisfiable,
    /// Not one byte range (several, or another unit): the whole file is sent.
    Ignored,
}
/// A `Range` header against a file of `len` bytes (RFC 9110 §14.1.2, one range).
fn byte_range(value: &str, len: u64) -> Range {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return Range::Ignored;
    };
    if spec.contains(',') {
        return Range::Ignored;
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return Range::Unsatisfiable;
    };
    let (first, last) = (first.trim(), last.trim());
    let parsed = if first.is_empty() {
        // The last `last` bytes.
        last.parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .map(|n| (len.saturating_sub(n), len))
    } else {
        first.parse::<u64>().ok().and_then(|start| {
            let end = if last.is_empty() {
                Some(len)
            } else {
                last.parse::<u64>()
                    .ok()
                    .filter(|l| *l >= start)
                    .map(|l| l.saturating_add(1).min(len))
            };
            end.map(|end| (start, end))
        })
    };
    match parsed {
        Some((start, end)) if start < end => Range::Bytes(start, end),
        _ => Range::Unsatisfiable,
    }
}

pub fn admin_router(state: AppState) -> Router {
    let routes = Router::new()
        .route(
            "/v1/groups/{id}",
            axum::routing::put(curate_group).delete(uncurate_group),
        )
        .route(
            "/v1/suppressions",
            get(suppressions::list).post(suppressions::suppress),
        )
        .route("/v1/suppressions/log", get(suppressions::log))
        .route(
            "/v1/suppressions/{id}",
            axum::routing::delete(suppressions::lift),
        )
        .route("/v1/resources/{id}/document", get(admin_document))
        .route("/metrics", get(metrics))
        .route("/v1/info", get(admin_info))
        .route(HEALTHZ, get(healthz));
    with_admin_layers(routes, state)
}
/// The admin listener's health route.
pub const HEALTHZ: &str = "/healthz";
/// How long the health route waits for the database.
const HEALTHZ_TIMEOUT: Duration = Duration::from_secs(1);
/// `GET /healthz`: 200 when the database answers `SELECT 1` within a second and no background
/// task has ended; 503 otherwise. Only on the admin listener, and the one route there that takes
/// no admin token: it says nothing but whether the daemon is well.
async fn healthz(State(state): State<AppState>) -> Response {
    if state.stopping.load(std::sync::atomic::Ordering::SeqCst) {
        return (StatusCode::SERVICE_UNAVAILABLE, "stopping").into_response();
    }
    let select = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.pool);
    match tokio::time::timeout(HEALTHZ_TIMEOUT, select).await {
        Ok(Ok(_)) => (StatusCode::OK, "ok").into_response(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "database unavailable").into_response(),
    }
}
/// The admin listener's layer stack around `routes`: the panic backstop innermost, then the
/// request deadline, the bearer check, the `Host` check, so a request for another host or
/// without the credential never reaches a handler, and the request count outermost. No CORS.
/// Public so a test can mount a route under exactly this stack.
pub fn with_admin_layers(routes: Router<AppState>, state: AppState) -> Router {
    panic_backstop(routes, &state, "admin")
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            request_deadline,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin_auth,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin_host,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin_requests,
        ))
        .with_state(state)
}
/// Answers 421 to a request whose `Host` (or HTTP/2 authority) the admin listener does not serve
/// ([`admin_host_allowed`]). A browser always sends one, so a request with neither comes from
/// another kind of client and passes.
async fn admin_host(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let authority = match request.headers().get(header::HOST) {
        Some(value) => Some(value.to_str().unwrap_or_default()),
        None => request.uri().authority().map(|a| a.as_str()),
    };
    if authority.is_some_and(|a| !admin_host_allowed(a, &state.config.admin_hosts)) {
        return (StatusCode::MISDIRECTED_REQUEST, "admin host not allowed").into_response();
    }
    next.run(request).await
}
/// Whether the admin listener serves `authority` (`host[:port]`): `localhost`, an IP address, or
/// one of `admin_hosts`. A page that rebinds its own name to this machine still sends that name;
/// a browser sends an IP address only for a page this listener itself served.
fn admin_host_allowed(authority: &str, admin_hosts: &[String]) -> bool {
    let Ok(authority) = authority.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    if authority.as_str().contains('@') {
        return false;
    }
    let host = authority.host();
    let literal = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if literal.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    host == "localhost" || admin_hosts.contains(&host)
}
async fn admin_auth(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.method() == axum::http::Method::GET && request.uri().path() == HEALTHZ {
        return next.run(request).await;
    }
    if let Some(expected) = &state.config.admin_token {
        let supplied = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "));
        let valid = supplied.is_some_and(|supplied| {
            // Compare fixed-size MACs with RustCrypto's constant-time verifier, including wrong-length credentials.
            let mut wanted = SimpleHmac::<blake3::Hasher>::new_from_slice(expected.as_bytes())
                .expect("HMAC accepts any key length");
            wanted.update(b"pinakes admin bearer credential");
            let mut got = SimpleHmac::<blake3::Hasher>::new_from_slice(supplied.as_bytes())
                .expect("HMAC accepts any key length");
            got.update(b"pinakes admin bearer credential");
            wanted.verify_slice(&got.finalize().into_bytes()).is_ok()
        });
        if !valid {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                "admin credential required",
            )
                .into_response();
        }
    }
    next.run(request).await
}
/// How long a scrape waits for the database gauges: below a scraper's usual ten seconds.
const METRICS_REFRESH: Duration = Duration::from_secs(8);
/// The registry, whatever the database does: when the gauges read from it cannot be refreshed
/// within `METRICS_REFRESH` they keep their last values and the failure is counted
/// (`pinakes_metrics_refresh_failures_total`), so a slow or failed read never hides the
/// process's own counters from a scrape. Until the gauges have been read once they hold no
/// value: the answer is 503 then, never zeros that would read as facts (an ingestion that
/// never succeeded). The queue's gauges are read last, by a statement of their own
/// (`Metrics::refresh`): when that alone fails, the other gauges hold what was just read and
/// the queue's keep their last values (no series before their first read).
async fn metrics(State(state): State<AppState>) -> Result<Response, ApiError> {
    // Within the request's own deadline too, so the answer is the registry and not a 504.
    let deadline = Duration::from_secs(state.config.api.request_timeout_secs.saturating_sub(1));
    let wait = METRICS_REFRESH.min(deadline);
    let refresh = tokio::time::timeout(wait, state.metrics.refresh(&state.pool))
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the database read took too long")));
    if let Err(error) = refresh {
        state.metrics.refresh_failures.inc();
        tracing::warn!(error=%crate::resolver::log_error(&error),"metrics refresh failed");
        if !state.metrics.ever_refreshed() {
            return Err(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "metrics are not ready: the database has not been read yet".into(),
            ));
        }
    }
    Ok((
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        state.metrics.encode()?,
    )
        .into_response())
}

/// `GET /v1/groups/{id}`: what joined the group and every member's own card. A group is a hint
/// that the members are one thing on several services; nothing about them is merged.
#[derive(Serialize, ToSchema)]
pub struct GroupDetail {
    pub id: String,
    /// The type most members have (ties by name).
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    /// An operator set the members.
    pub curated: bool,
    /// The identifiers two or more members share (`cite:…`, `ics_feed:…`, `ics_uid:…`).
    pub keys: Vec<String>,
    /// Every member's card, by ID and then member key.
    pub members: Vec<Card>,
}
#[utoipa::path(get,tag="Groups",path="/v1/groups/{id}",params(("id"=String,Path)),responses((status=200,body=GroupDetail,description="The group"),(status=400,description="Invalid ID or disabled module"),(status=404,description="Unknown group")))]
pub async fn group(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<GroupDetail>, ApiError> {
    if !model::valid_id(&id) || !state.config.groups.enabled {
        return Err(ApiError::bad("invalid or disabled group"));
    }
    group_detail(
        &state.pool,
        &id,
        (same_event(&state.config), same_recording(&state.config)),
        &state.config,
    )
    .await?
    .map(Json)
    .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "group not found".into()))
}
async fn group_detail(
    pool: &PgPool,
    id: &str,
    hints: (bool, bool),
    config: &Config,
) -> Result<Option<GroupDetail>, ApiError> {
    let curated: Option<bool> = sqlx::query_scalar("SELECT curated FROM \"group\" WHERE id=$1")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    let Some(curated) = curated else {
        return Ok(None);
    };
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT k.key FROM resource_group k JOIN group_unit u USING(unit_id) JOIN resource r ON r.id=u.resource_id WHERE u.group_id=$1 AND NOT r.suppressed AND NOT only_previewed(u.resource_id) GROUP BY k.key HAVING count(DISTINCT k.unit_id)>1 ORDER BY k.key",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    let rows: Vec<Value> = sqlx::query_scalar(&[
            "SELECT to_jsonb(d)||jsonb_build_object('group',group_hint(d.unit_id),'maybe_same',",
            &maybe_same_sql("d.unit_id", "d.type_path", 3, "$2", "$3"),
            ",'also_on',also_on(d.unit_id,d.unit_id,8,true)) FROM group_unit u CROSS JOIN LATERAL (SELECT * FROM group_member_document WHERE unit_id=u.unit_id OFFSET 0) d WHERE u.group_id=$1 AND NOT only_previewed(u.resource_id) AND NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=u.resource_id) ORDER BY d.id,d.unit_id",
        ]
        .concat(),
    )
    .bind(id)
    .bind(hints.0)
    .bind(hints.1)
    .fetch_all(pool)
    .await?;
    // Every member is down or only previewed (an empty curated group may have none).
    if rows.is_empty()
        && (!curated
            || sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM group_unit WHERE group_id=$1)")
                .bind(id)
                .fetch_one(pool)
                .await?)
    {
        return Ok(None);
    }
    let mut members = rows.iter().map(card).collect::<Result<Vec<_>, _>>()?;
    with_refs(pool, members.iter_mut()).await?;
    shown(members.iter_mut(), config);
    let mut types = BTreeMap::<&str, usize>::new();
    for t in members.iter().filter_map(|m| m.type_name.as_deref()) {
        *types.entry(t).or_default() += 1;
    }
    let type_name = types
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
        .map(|(t, _)| (*t).to_owned());
    Ok(Some(GroupDetail {
        id: id.into(),
        type_name,
        curated,
        keys,
        members,
    }))
}
pub async fn curate_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<crate::groups::Curation>,
) -> Result<Json<GroupDetail>, ApiError> {
    crate::groups::curate(&state.pool, &id, body, &state.config.groups)
        .await
        .map_err(|e| {
            tracing::warn!(error=%crate::resolver::log_error(&e),"group curation failed");
            if e.is::<crate::groups::GroupBusy>() {
                return ApiError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "group writer busy; retry later".into(),
                );
            }
            if !e.is::<crate::groups::CurationError>() {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "group curation unavailable".into(),
                )
            } else {
                ApiError::bad("invalid group curation")
            }
        })?;
    group_detail(
        &state.pool,
        &id,
        (same_event(&state.config), same_recording(&state.config)),
        &state.config,
    )
    .await?
    .map(Json)
    .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "group not found".into()))
}
/// `DELETE /v1/groups/{id}` (admin listener only): undo a curation ([`crate::groups::uncurate`]).
/// 204 when it was a curated group, 404 when it is no curated group, 400 for an invalid ID or
/// with groups off, 503 while the group writer or the write order is busy.
pub async fn uncurate_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let undone = crate::groups::uncurate(&state.pool, &id, &state.config.groups)
        .await
        .map_err(|e| {
            tracing::warn!(error=%crate::resolver::log_error(&e),"undoing a group curation failed");
            if e.is::<crate::groups::GroupBusy>() {
                ApiError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "group writer busy; retry later".into(),
                )
            } else if e.is::<crate::groups::CurationError>() {
                ApiError::bad("invalid group curation")
            } else {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "group curation unavailable".into(),
                )
            }
        })?;
    if undone {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            "no curated group with this ID".into(),
        ))
    }
}
#[cfg(test)]
mod tests {
    use super::state::{PreviewSlot, Previews};
    use super::*;

    /// A read of `resource_score`'s row estimate that fails keeps the last estimate read, for
    /// another minute; with none read yet it counts as none.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_failed_estimate_read_keeps_the_last_estimate(pool: PgPool) {
        let state = AppState::new(pool.clone(), crate::config::Config::default()).unwrap();
        let stale = std::time::Instant::now()
            .checked_sub(2 * SCORED_FOR)
            .expect("an instant two minutes back");
        *state.scored.lock().unwrap() = Some((stale, 30_000.0));
        pool.close().await;
        assert!(
            scored_at_least(&state, 20_000).await,
            "the last estimate stands"
        );
        let (read_at, estimate) = state.scored.lock().unwrap().expect("kept");
        assert_eq!(estimate, 30_000.0);
        assert!(read_at > stale, "for another minute");
        *state.scored.lock().unwrap() = None;
        assert!(!scored_at_least(&state, 20_000).await, "none read: none");
    }

    /// The other holders of a shared key ([`REPLACERS`]' `NOT EXISTS`) are read through the key
    /// index alone, in a custom plan and in the generic plan a prepared statement turns to after
    /// five runs, while the key index holds entries it has not merged yet (as after an import,
    /// before a vacuum) and the resource tables are analyzed: never through an index of the
    /// catalogues' cards, which reads every card of both. The index entries read stay the same as MusicBrainz grows from 3,000 to 23,000.
    #[sqlx::test(migrations = "../../migrations")]
    async fn replacers_read_a_keys_holders_through_the_key_index(pool: PgPool) {
        let cards = |catalogue: &'static str, from: i32, count: i32| {
            let pool = pool.clone();
            async move {
                sqlx::query("INSERT INTO catalogue_card(catalogue,source,source_id,uri,type,name,keys,fame,content_hash,seen_generation) SELECT $1,$1,'x/'||n,'https://'||$1||'.example/'||n,'Thing','Thing '||n,ARRAY[$1||':'||n],0,sha256(($1||n)::bytea),1 FROM generate_series($2::int,$2+$3-1) n")
                    .bind(catalogue)
                    .bind(from)
                    .bind(count)
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("ANALYZE catalogue_card,resource,resource_key")
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        };
        // No vacuum merges the key index's pending entries while the test reads.
        sqlx::query("ALTER TABLE catalogue_card SET (autovacuum_enabled=false)")
            .execute(&pool)
            .await
            .unwrap();
        // A Wikidata item and a MusicBrainz artist sharing a key, and the resource built from the
        // artist holding it.
        let ids: Vec<i64> = sqlx::query_scalar("INSERT INTO catalogue_card(catalogue,source,source_id,uri,type,name,keys,fame,content_hash,seen_generation) VALUES ('wikidata','wikidata','Q1','https://en.wikipedia.org/wiki/Item_1','MusicGroup','Shared Band',ARRAY['wikidata:Q1','mb:artist:m'],1,sha256('w'),1),('musicbrainz','musicbrainz','artist/m','https://musicbrainz.org/artist/m','MusicGroup','Shared Band',ARRAY['mb:artist:m'],1,sha256('a'),1) RETURNING id")
            .fetch_all(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO resource(id,uri,catalogue_card,status) VALUES (md5('x'),'https://musicbrainz.org/artist/m',$1,'ok')")
            .bind(ids[1])
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO resource_key(resource_id,key,source,via,expires_at) VALUES (md5('x'),'mb:artist:m','catalogue','catalogue',now()+interval '30 days')")
            .execute(&pool)
            .await
            .unwrap();
        for catalogue in [
            "osm",
            "openalex",
            "podcastindex",
            "tranco",
            "software",
            "gleif",
            "openfoodfacts",
        ] {
            cards(catalogue, 0, 300).await;
        }
        cards("musicbrainz", 0, 3000).await;
        let catalogues: Vec<String> = crate::catalogue::Catalogue::ALL
            .iter()
            .map(|c| c.name().to_owned())
            .collect();
        // The catalogue_card indexes each plan reads, and the entries read from them.
        let reads = || async {
            let mut found = vec![];
            for mode in ["force_custom_plan", "force_generic_plan"] {
                // A statement prepared in SQL, as the pool's are: values bound to an `EXPLAIN`
                // are planned as constants, a custom plan whatever `plan_cache_mode` says.
                let mut tx = pool.begin().await.unwrap();
                for statement in [
                    format!("SET LOCAL plan_cache_mode = {mode}"),
                    format!("PREPARE replacers(bigint[],text[]) AS {REPLACERS}"),
                ] {
                    sqlx::raw_sql(&statement).execute(&mut *tx).await.unwrap();
                }
                let plan: Value = sqlx::query_scalar(&format!(
                    "EXPLAIN (ANALYZE, FORMAT JSON) EXECUTE replacers('{{{}}}','{{{}}}')",
                    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(","),
                    catalogues.join(",")
                ))
                .fetch_one(&mut *tx)
                .await
                .unwrap();
                sqlx::raw_sql("DEALLOCATE replacers")
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tx.rollback().await.unwrap();
                fn walk(node: &Value, out: &mut BTreeMap<String, u64>) {
                    if node["Relation Name"] == "catalogue_card" && node["Node Type"] == "Seq Scan"
                    {
                        *out.entry("seq scan".into()).or_default() += 1;
                    }
                    if let Some(index) = node["Index Name"]
                        .as_str()
                        .filter(|i| i.starts_with("catalogue_card"))
                    {
                        let rows = |k: &str| node[k].as_f64().unwrap_or(0.0);
                        *out.entry(index.to_owned()).or_default() +=
                            (rows("Actual Rows") * rows("Actual Loops").max(1.0)) as u64;
                    }
                    for child in node["Plans"].as_array().into_iter().flatten() {
                        walk(child, out);
                    }
                }
                let mut out = BTreeMap::new();
                walk(&plan[0]["Plan"], &mut out);
                found.push((mode, out));
            }
            found
        };
        let small = reads().await;
        for (mode, read) in &small {
            assert_eq!(
                read.keys().map(String::as_str).collect::<Vec<_>>(),
                ["catalogue_card_keys_idx", "catalogue_card_pkey"],
                "{mode}: {read:?}"
            );
        }
        cards("musicbrainz", 3000, 20_000).await;
        let grown = reads().await;
        assert_eq!(grown, small, "index entries read");
    }

    /// A refund goes into the minute it was charged in: once that minute's entry has ended and a
    /// new one began, the units stay spent; within it, they come back.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_refund_goes_into_the_minute_it_was_charged_in(pool: PgPool) {
        let state = AppState::new(pool, Config::default()).unwrap();
        let key = "api-ip:127.0.0.9".to_owned();
        let keys = [(key.clone(), 100)];
        let spent = || async { state.limiter.lock().await.get(&key).map(|(_, n)| *n) };
        let minute = state.budget(&keys, 10, "over", 12).await.unwrap();
        state.refund(&key, minute, 11).await;
        assert_eq!(spent().await, Some(1));
        let minute = state.budget(&keys, 10, "over", 12).await.unwrap();
        // The minute ends and the next begins (another request of the same address).
        state
            .limiter
            .lock()
            .await
            .insert(key.clone(), (Instant::now() + Duration::from_millis(1), 3));
        state.refund(&key, minute, 11).await;
        assert_eq!(spent().await, Some(3));
    }

    /// A statement cancelled by its `statement_timeout` is a busy search (503, counted as
    /// `budget`) only when the read had a turn's deadline; without one (a read of the pool's own
    /// timeout) it is a search that ran past its time, and not counted as `budget`.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_cancelled_read_is_busy_only_with_a_deadline(pool: PgPool) {
        let cancelled = || async {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query("SET LOCAL statement_timeout = '10ms'")
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("SELECT pg_sleep(1)")
                .execute(&mut *tx)
                .await
                .unwrap_err()
        };
        let spent = crate::telemetry::search_index_busy_count("budget");
        let error = card_read_error(cancelled().await, None);
        assert!(is_search_timed_out(&error));
        assert!(!is_card_read_busy(&error));
        assert_eq!(crate::telemetry::search_index_busy_count("budget"), spent);
        let deadline = Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
        let error = card_read_error(cancelled().await, deadline);
        assert!(is_card_read_busy(&error));
        assert!(crate::telemetry::search_index_busy_count("budget") > spent);
    }

    /// Each statement of a page's prefix reads `resource_score` through its index in order, never
    /// a sort of every score: `resource_score_rank_idx` holds `RANK_KEY` as written (a key that
    /// differed from it, in a digit or a cast, could only be read by a sort), and
    /// `resource_score_newest_idx` the newest reference. Sequential scans, bitmaps and sorts are
    /// priced out, so a plan without the index shows as one with them.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_prefix_reads_its_index_in_order(pool: PgPool) {
        let mut conn = pool.acquire().await.unwrap();
        sqlx::raw_sql("SET enable_seqscan=off; SET enable_bitmapscan=off; SET enable_sort=off")
            .execute(&mut *conn)
            .await
            .unwrap();
        for (order, index, below) in [
            (PrefixOrder::Activity, "resource_score_rank_idx", "1e9"),
            (PrefixOrder::Recent, "resource_score_newest_idx", "2e9"),
        ] {
            let [top, tied, next] = prefix_statements(order);
            for (statement, args) in [
                (top, format!("{below},1000")),
                (tied, format!("{below},0,11001")),
                (next, below.to_owned()),
            ] {
                sqlx::raw_sql(&format!("PREPARE p AS {statement}"))
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                let plan: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN EXECUTE p({args})"))
                    .fetch_all(&mut *conn)
                    .await
                    .unwrap();
                sqlx::raw_sql("DEALLOCATE p")
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                let plan = plan.join("\n");
                assert!(
                    plan.contains(&format!("Index Scan using {index} "))
                        || plan.contains(&format!("Index Only Scan using {index} ")),
                    "{statement}:\n{plan}"
                );
                assert!(
                    !plan.contains("Sort") && !plan.contains("Seq Scan"),
                    "{statement}:\n{plan}"
                );
            }
        }
    }

    /// The trending window is `{n}h` or `{n}d`; any other text, whatever its last character,
    /// is refused and never panics.
    #[test]
    fn the_trend_window_refuses_text_that_ends_in_any_character() {
        let hours = |w| trend_window(Some(w)).ok().map(|d| d.num_hours());
        assert_eq!(hours("1h"), Some(1));
        assert_eq!(hours("90d"), Some(90 * 24));
        assert_eq!(trend_window(None).unwrap().num_days(), 7);
        for bad in [
            "", "h", "d", "é", "1é", "1😀", "😀", "0h", "91d", "2161h", "1m", "-1d", "1.5d", "h1",
            "12345h", "1hh",
        ] {
            assert!(trend_window(Some(bad)).is_err(), "{bad:?}");
        }
    }

    /// The card-by-card cluster count reads the partial point index of each catalogue whose cards
    /// have places, and no other catalogue, with every catalogue of the default configuration on (a bound list of names would read none).
    #[sqlx::test(migrations = "../../migrations")]
    async fn cluster_cards_read_each_catalogues_point_index(pool: PgPool) {
        let config = Config::default();
        let catalogues: Vec<String> = config
            .catalogues
            .enabled_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert!(catalogues.len() > 1 && catalogues.iter().any(|c| c == "osm"));
        let mut sql = QueryBuilder::<Postgres>::new(
            "EXPLAIN (FORMAT JSON) SELECT count(*) FROM (SELECT 0::float8 AS x,0::float8 AS y,1 AS n WHERE false",
        );
        let tags = vec!["restaurant".to_owned()];
        push_cluster_cards(
            &mut sql,
            &catalogues,
            &[[8.4, 47.3, 8.7, 47.45]],
            None,
            None,
            &tags,
            false,
        );
        sql.push(") p");
        // Cards of every catalogue, almost all outside the view, as a real table holds them.
        for (i, catalogue) in catalogues.iter().enumerate() {
            sqlx::query(
                "INSERT INTO catalogue_card(catalogue,source,source_id,uri,type,name,point,seen_generation,content_hash) \
                 SELECT $1,$1,$1||n,'https://example.org/'||$1||'/'||n,'Place','X',\
                 ST_SetSRID(ST_MakePoint(CASE WHEN n<=5 THEN 8.5 ELSE -60+(n%100) END,CASE WHEN n<=5 THEN 47.35 ELSE -40+(n%50) END),4326),1,\
                 decode(md5($1||n)||md5(n||$1),'hex') FROM generate_series(1,$2) n",
            )
            .bind(catalogue)
            .bind(2000 + i as i32)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("ANALYZE catalogue_card")
            .execute(&pool)
            .await
            .unwrap();
        let plan: Value = sql.build_query_scalar().fetch_one(&pool).await.unwrap();
        // Every read of the card table is an index read on the view's box, through the
        // catalogue's partial index (a bound list of names proves no partial index's condition,
        // and reads the table).
        fn scans<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
            if node["Relation Name"] == "catalogue_card" {
                out.push(node);
            }
            for child in node["Plans"].as_array().into_iter().flatten() {
                scans(child, out);
            }
        }
        let mut found = vec![];
        scans(&plan[0]["Plan"], &mut found);
        assert_eq!(
            found.len(),
            catalogues.iter().filter(|c| has_places(c)).count(),
            "{plan}"
        );
        for scan in found {
            let cond = scan["Index Cond"]
                .as_str()
                .or_else(|| scan["Recheck Cond"].as_str())
                .unwrap_or_default();
            assert!(cond.contains("point &&"), "{scan}");
        }
        assert!(!plan.to_string().contains("\"Seq Scan\""), "{plan}");
    }

    /// One client holds at most two of the four cluster turns; another client takes the rest;
    /// a turn given back is the client's again.
    #[test]
    fn a_client_holds_at_most_its_share_of_cluster_turns() {
        let (a, b): (std::net::IpAddr, std::net::IpAddr) =
            ("192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap());
        let first = map_turn(Some(a)).unwrap();
        let _second = map_turn(Some(a)).unwrap();
        assert!(map_turn(Some(a)).is_none());
        // The same /64 is the same client.
        let _other = map_turn(Some(b)).unwrap();
        let _fourth = map_turn(Some("2001:db8::2".parse().unwrap())).unwrap();
        assert!(map_turn(Some("2001:db8::3".parse().unwrap())).is_none());
        drop(first);
        assert!(map_turn(Some(a)).is_some());
    }

    /// Exact members use Card.refs' bounded ranking; repeated members in a response share it.
    #[sqlx::test(migrations = "../../migrations")]
    async fn also_on_refs_share_card_bounds_and_exclude_non_exact_links(pool: PgPool) {
        let uri = "https://example.org/member";
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut expected = Vec::new();
        for k in 0..40i32 {
            let alias_uri = format!("https://example.org/member-{k:02}");
            let alias = store::ensure_resource(&pool, &alias_uri).await.unwrap();
            sqlx::query(
                "INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,'canonical')",
            )
            .bind(&alias)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
            // The older nine would win if the 31-alias cap were lost. Among recent links,
            // 0 and 1 both cap at 1,000, so URI (not their full counts) breaks the tie.
            let n = match k {
                0 => 1200,
                1 => 1500,
                31.. => 2000,
                _ => 2,
            };
            sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) SELECT $1,$2,'tag','music','/pub/app/tags/'||$1||'-'||n,now()-$3*interval '1 minute' FROM generate_series(1,$4) n")
                .bind(&alias).bind("y".repeat(52)).bind(k).bind(n).execute(&pool).await.unwrap();
            if k < 5 {
                expected.push(alias_uri);
            }
        }
        let blank = store::ensure_resource(&pool, "https://example.net/empty")
            .await
            .unwrap();
        let make = || {
            card(&serde_json::json!({
                "id": blank, "uri": "https://example.net/empty", "status": "ok",
                "also_on": [
                    {"id": id, "uri": uri},
                    {"id": id, "uri": uri, "derived": true},
                    {"id": id, "uri": uri, "kind": "maybe"},
                    {"id": blank, "uri": "https://example.net/empty"}
                ]
            }))
            .unwrap()
        };
        let mut cards: Vec<Card> = (0..50).map(|_| make()).collect();
        cards.push(card(&serde_json::json!({"id": id, "uri": uri, "status": "ok"})).unwrap());
        with_refs(&pool, cards.iter_mut()).await.unwrap();
        assert_eq!(cards.last().unwrap().refs, expected);
        for card in &cards[..50] {
            assert_eq!(card.also_on[0].refs, expected);
            for entry in &card.also_on[1..] {
                assert!(serde_json::to_value(entry).unwrap().get("refs").is_none());
            }
        }
    }

    #[sqlx::test(migrations = "../../migrations")]
    async fn also_on_refs_preserve_gone_social_alias_privacy(pool: PgPool) {
        let uri = "https://example.org/post/1";
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let alias = store::ensure_resource(&pool, "https://example.org/post/private-title")
            .await
            .unwrap();
        sqlx::query("INSERT INTO resource_alias(alias_id,root_id,basis) VALUES($1,$2,'canonical')")
            .bind(&alias)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let mut gone = ResourceMeta::new(uri, "activitypub", 3600);
        gone.set_type("SocialMediaPosting");
        gone.status = model::Status::Missing;
        sqlx::query("UPDATE resource SET status='error',doc=$2 WHERE id=$1")
            .bind(&id)
            .bind(serde_json::to_value(gone).unwrap())
            .execute(&pool)
            .await
            .unwrap();
        for rid in [&id, &alias] {
            sqlx::query("INSERT INTO reference(resource_id,author,kind,label,object_path,created_at) VALUES($1,$2,'tag','post','/pub/app/tags/'||$1,now())")
                .bind(rid).bind("y".repeat(52)).execute(&pool).await.unwrap();
        }
        let parent = store::ensure_resource(&pool, "https://example.net/parent")
            .await
            .unwrap();
        let mut c = card(&serde_json::json!({"id":parent,"uri":"https://example.net/parent","status":"ok","also_on":[{"id":id,"uri":uri}]})).unwrap();
        with_refs(&pool, [&mut c]).await.unwrap();
        assert!(
            serde_json::to_value(&c.also_on[0])
                .unwrap()
                .get("refs")
                .is_none(),
            "canonical only; no title-bearing aliases"
        );
    }
    /// A card whose link is not a web page opens in the `https:` page its source read it from,
    /// named by its site (else the page's host); a web link, a Pubky object, an `http:` page and
    /// a card gone upstream get none, and a card's own clients stay as they are.
    #[test]
    fn a_card_whose_link_is_not_a_web_page_opens_in_its_page() {
        let row = |uri: &str, site: &str, page: Option<&str>, status: &str| {
            let mut doc = ResourceMeta::new(uri, "mempool", 3600);
            doc.site = site.into();
            if let Some(page) = page {
                doc.attributes.insert("page_url".into(), page.into());
            }
            json!({"id": "0".repeat(32), "uri": uri, "status": status, "doc": doc})
        };
        let open_in = |row: Value| serde_json::to_value(card(&row).unwrap().open_in).unwrap();
        let page = "https://mempool.space/tx/ab";
        let long = format!(
            "https://commons.wikimedia.org/wiki/File:{}",
            "%D0%96".repeat(40)
        );
        let mut cut = ResourceMeta::new("commons:File:x", "commons", 3600);
        cut.attributes.insert("page_url".into(), long.clone());
        let cut = cut.bounded(&["page_url"]).unwrap();
        let long = cut.attributes["page_url"].clone();
        assert_eq!(long.len(), model::ATTRIBUTE_VALUE_CAP);
        let mut cut = ResourceMeta::new("commons:File:x", "commons", 3600);
        let raw = format!(
            "https://commons.wikimedia.org/wiki/File:x{}",
            "€".repeat(80)
        );
        cut.attributes.insert("page_url".into(), raw);
        let wide = cut.bounded(&["page_url"]).unwrap().attributes["page_url"].clone();
        assert!(wide.len() < model::ATTRIBUTE_VALUE_CAP && url::Url::parse(&wide).is_ok());
        assert_eq!(
            open_in(row("btc:tx/ab", "mempool.space", Some(page), "ok")),
            json!([{"client": "mempool.space", "url": page}])
        );
        assert_eq!(
            open_in(row(
                "uniprot:P69905",
                "",
                Some("https://www.uniprot.org/uniprotkb/P69905"),
                "ok"
            )),
            json!([{"client": "www.uniprot.org", "url": "https://www.uniprot.org/uniprotkb/P69905"}])
        );
        for (uri, page, status) in [
            ("https://example.org/a", Some("https://example.org/a"), "ok"),
            ("pubky://u/pub/app/x", Some("https://app.example/x"), "ok"),
            ("btc:tx/ab", Some("http://mempool.space/tx/ab"), "ok"),
            ("btc:tx/ab", Some("javascript:alert(1)"), "ok"),
            ("btc:tx/ab", Some(page), "missing"),
            // Cut to the attribute cap when it was stored: it may link a page that is not there.
            ("commons:File:x", Some(&*long), "ok"),
            // Cut on a character boundary, short of the cap.
            ("commons:File:x", Some(&*wide), "ok"),
            // A user or a credential in the page.
            ("btc:tx/ab", Some("https://user@mempool.space/tx/ab"), "ok"),
            ("btc:tx/ab", Some("https://u:p@mempool.space/tx/ab"), "ok"),
            (
                "btc:tx/ab",
                Some("https://mempool.space/tx/ab?token=x"),
                "ok",
            ),
            ("isbn:9780140328721", None, "ok"),
        ] {
            assert_eq!(
                open_in(row(uri, "x", page, status)),
                json!([]),
                "{uri} {page:?} {status}"
            );
        }
        // Its own clients win over the page.
        let mut own = row("btc:tx/ab", "mempool.space", Some(page), "ok");
        own["doc"]["open_in"] = json!([{"client": "App", "url": "https://app.example/ab"}]);
        assert_eq!(
            open_in(own),
            json!([{"client": "App", "url": "https://app.example/ab"}])
        );
    }
    /// Up to three letters or digits match at word starts; longer text, other signs and scripts
    /// written without spaces keep the match inside the name.
    #[test]
    fn short_queries_match_word_starts() {
        let start = |text: &str| word_start(text).map(|w| (w.patterns, w.words));
        assert_eq!(start("lol"), Some((vec!["%lol%".into()], "lol".into())));
        assert_eq!(start(" AI "), Some((vec!["%AI%".into()], "AI".into())));
        assert_eq!(
            start("a b"),
            Some((vec!["%a%".into(), "%b%".into()], "a\\s+b".into()))
        );
        // Letters, digits and the marks a word is written with never start a word; signs do.
        for inside in [
            'a',
            'É',
            'ß',
            'Ж',
            '²',
            '①',
            'ℹ',
            '\u{301}',
            '\u{94D}',
            '\u{200D}',
            '\u{10330}',
        ] {
            assert!(word_char(inside), "{inside:?}");
        }
        for sign in [
            ' ', '/', '.', '-', '_', '™', '・', '🔥', '\u{964}', '\u{218A}', '«', '字', 'の', 'ก',
        ] {
            assert!(!word_char(sign), "{sign:?}");
        }
        let regex = word_start_regex();
        assert!(
            regex.starts_with("(^|[^\\u0030-\\u0039\\u0041-\\u005a"),
            "{regex}"
        );
        assert!(
            regex.ends_with("])") && regex.contains("\\U0001") && !regex.contains("\\U0002"),
            "{regex}"
        );
        assert_eq!(start("été").unwrap().1, "été");
        assert_eq!(start("x²").unwrap().1, "x²");
        for longer_or_other in [
            "lola",
            "ab cd",
            "c++",
            "c#",
            "a'b",
            "a%",
            "a_",
            "a\\",
            "音乐",
            "ไทย",
            "ㄅㄆ",
            "\u{1B001}",
            "فن",
            "ספר",
            "",
            "  ",
        ] {
            assert!(start(longer_or_other).is_none(), "{longer_or_other:?}");
        }
    }
    /// A tag equals a text search when it spells the same words joined by a space, a hyphen, an
    /// underscore or nothing, in any case; and an empty `q` ranks nothing by relevance.
    #[test]
    fn relevance_spellings_and_default() {
        assert_eq!(
            label_spellings("  Daft   PUNK "),
            ["daft punk", "daft-punk", "daft_punk", "daftpunk"]
        );
        assert_eq!(label_spellings("Music"), ["music"]);
        let search = |q: Option<&str>, sort: Option<&str>, related: bool| SearchQuery {
            q: q.map(Into::into),
            sort: sort.map(Into::into),
            related: related.then(|| "a".repeat(32)),
            ..Default::default()
        };
        assert_eq!(
            effective_sort(&search(Some("music"), None, false)),
            Some("relevance")
        );
        assert_eq!(effective_sort(&search(Some(""), None, false)), None);
        assert_eq!(effective_sort(&search(None, None, false)), None);
        assert_eq!(effective_sort(&search(Some("music"), None, true)), None);
        assert_eq!(
            effective_sort(&search(Some("music"), Some("recent"), false)),
            Some("recent")
        );
        assert!(validate_search(&search(None, Some("relevance"), false)).is_err());
        assert!(validate_search(&search(Some("music"), Some("relevance"), false)).is_ok());
    }
    /// Every per-client limit counts an IPv6 client by its /64 and an IPv4 address written as
    /// IPv6 as that IPv4 address: the per-IP budget an MCP tool's Nexus reads spend (`charge`),
    /// a preview's per-client budget, the share of the hour's new previews (whose place, given
    /// back, frees the share again) and the ODbL dump downloads. Another /64 has its own.
    #[sqlx::test(migrations = "../../migrations")]
    async fn every_per_client_limit_counts_an_ipv6_client_by_its_64(pool: PgPool) {
        let ip = |a: &str| a.parse::<std::net::IpAddr>().unwrap();
        let (one, same, other) = (
            ip("2001:db8:9:1::1"),
            ip("2001:db8:9:1:ffff::2"),
            ip("2001:db8:9:2::1"),
        );
        let (v4, mapped) = (ip("192.0.2.40"), ip("::ffff:192.0.2.40"));
        let mut config = Config::default();
        config.api.requests_per_minute = 1;
        config.preview.requests_per_minute = 1;
        config.preview.uri_requests_per_minute = 100;
        config.preview_new_per_hour = 100;
        config.preview_new_per_client_per_hour = 1;
        config.osm.dump_downloads_per_hour = 1;
        let state = AppState::new(pool, config).unwrap();
        for (first, second) in [(one, same), (mapped, v4)] {
            state.charge(first, 1).await.unwrap();
            assert_eq!(
                state.charge(second, 1).await.unwrap_err().0,
                StatusCode::TOO_MANY_REQUESTS
            );
            state.preview_budget(first, "a").await.unwrap();
            assert_eq!(
                state.preview_budget(second, "b").await.unwrap_err().0,
                StatusCode::TOO_MANY_REQUESTS
            );
            state.download_budget(first).await.unwrap();
            assert_eq!(
                state.download_budget(second).await.unwrap_err().0,
                StatusCode::TOO_MANY_REQUESTS
            );
            let place = state.reserve_preview(first).ok().unwrap();
            assert_eq!(
                state.reserve_preview(second).err().unwrap().0,
                StatusCode::TOO_MANY_REQUESTS
            );
            drop(place);
            state.reserve_preview(second).ok().unwrap().keep();
            assert!(state.reserve_preview(first).is_err());
        }
        state.charge(other, 1).await.unwrap();
        state.preview_budget(other, "c").await.unwrap();
        state.download_budget(other).await.unwrap();
        state.reserve_preview(other).ok().unwrap().keep();
    }
    /// A place in the hour of new previews is given back when its request ends before the link
    /// is stored (an error, a client gone), and stays once kept.
    #[test]
    fn a_preview_place_is_given_back_unless_kept() {
        let previews: Previews = Arc::default();
        let by: std::net::IpAddr = "127.0.0.2".parse().unwrap();
        let take = || {
            let at = Instant::now();
            previews.lock().unwrap().push_back((at, by));
            PreviewSlot {
                previews: previews.clone(),
                at,
                by,
                kept: false,
            }
        };
        let kept = take();
        drop(take());
        assert_eq!(previews.lock().unwrap().len(), 1);
        kept.keep();
        assert_eq!(previews.lock().unwrap().len(), 1);
    }
    /// The admin listener serves `localhost`, IP addresses and the configured names, on any port,
    /// and nothing else: not a rebinding page's own name, not one dressed as loopback.
    #[test]
    fn the_admin_listener_serves_loopback_addresses_and_its_own_names() {
        let names = ["metrics.internal".to_owned()];
        for allowed in [
            "localhost",
            "localhost:9090",
            "LocalHost.:9090",
            "127.0.0.1",
            "127.0.0.1:9090",
            "[::1]:9090",
            "[::1]",
            "10.1.2.3:9090",
            "metrics.internal:9090",
            "METRICS.internal",
        ] {
            assert!(admin_host_allowed(allowed, &names), "{allowed}");
        }
        for refused in [
            "attacker.example",
            "attacker.example:9090",
            "localhost.attacker.example",
            "127.0.0.1.nip.io:9090",
            "metrics.internal.attacker.example",
            "user@127.0.0.1:9090",
            "",
            "local host",
            "[::1",
        ] {
            assert!(!admin_host_allowed(refused, &names), "{refused}");
        }
        assert!(!admin_host_allowed("metrics.internal", &[]));
    }
    /// Every form of key a registered source records (`also_on::Source::key_forms`) searches
    /// back exactly as recorded: `key=` with the key a read lists finds that key.
    #[test]
    fn every_key_form_searches_back() {
        for source in crate::also_on::registered() {
            let id = source.id();
            // A namespace a source keeps one object of is one it records keys in.
            for namespace in source.single_namespaces() {
                assert!(
                    source.key_forms().iter().any(|(n, _)| n == namespace),
                    "{id}: no key form for {namespace}"
                );
            }
            for (namespace, example) in source.key_forms() {
                let key = format!("{namespace}:{example}");
                assert!(crate::also_on::valid_key(&key), "{id}: {key}");
                let filter = key_filter(&key).unwrap_or_else(|_| panic!("{id}: {key} is a 400"));
                assert!(
                    filter.keys.contains(&key),
                    "{id}: {key} searches {:?}",
                    filter.keys
                );
            }
        }
        // The sources recording a product's barcode (on its card or a derived link), while
        // they are in this build.
        for source in crate::also_on::registered()
            .iter()
            .filter(|s| ["product_keys", "open_food_facts"].contains(&s.id()))
        {
            let id = source.id();
            assert!(source.key_forms().iter().any(|(n, _)| *n == "gtin"), "{id}");
        }
        let apple = [("podcast:apple", "1")];
        assert!(crate::also_on::of_form(&apple, "podcast:apple:1"));
        assert!(!crate::also_on::of_form(&apple, "podcast:apple:"));
        assert!(!crate::also_on::of_form(&apple, "podcast:apple_episode:1"));
    }
    /// A request axum could not read is answered with what its route takes.
    #[test]
    fn a_rejection_says_what_the_route_takes() {
        use axum::http::Method;
        let m = |method: Method, path: &str, status| rejection_message(&method, path, status);
        assert_eq!(
            m(
                Method::POST,
                "/v1/resolve",
                StatusCode::UNPROCESSABLE_ENTITY
            ),
            "the body must be a JSON object with a `uri` string"
        );
        assert!(m(
            Method::POST,
            "/v1/resources/lookup",
            StatusCode::BAD_REQUEST
        )
        .contains("`uris`"));
        assert!(m(
            Method::POST,
            "/v1/occurrences/lookup",
            StatusCode::BAD_REQUEST
        )
        .contains("`resource_ids`"));
        assert!(m(Method::PUT, "/v1/groups/abc", StatusCode::BAD_REQUEST).contains("`members`"));
        assert!(m(Method::GET, "/v1/search", StatusCode::BAD_REQUEST).contains("query parameter"));
        assert_eq!(
            m(Method::POST, "/v1/resolve", StatusCode::PAYLOAD_TOO_LARGE),
            "the body is over 2 MB"
        );
        assert!(m(
            Method::POST,
            "/v1/resolve",
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        )
        .contains("application/json"));
    }
    /// A link on a known service is named by it, even before its card is read.
    #[test]
    fn a_known_service_is_named_before_its_card_is_read() {
        // A member still pending: no document site, only its host.
        let apple = "https://music.apple.com/gb/artist/657515";
        assert_eq!(
            site(apple, None, Some("music.apple.com")).as_deref(),
            Some("Apple Music")
        );
        // A page's own site name never replaces the service's.
        assert_eq!(
            site(apple, Some("Web Player"), Some("music.apple.com")).as_deref(),
            Some("Apple Music")
        );
        assert_eq!(
            site(
                "https://de.m.wikipedia.org/wiki/Paris",
                None,
                Some("de.m.wikipedia.org")
            )
            .as_deref(),
            Some("Wikipedia (de)")
        );
        assert_eq!(
            site(
                "https://musicbrainz.org/isrc/GBUM71029604",
                None,
                Some("musicbrainz.org")
            )
            .as_deref(),
            Some("MusicBrainz")
        );
        assert_eq!(
            site(
                "https://www.wikidata.org/wiki/Q90",
                None,
                Some("www.wikidata.org")
            )
            .as_deref(),
            Some("Wikidata")
        );
        // Any other page: its document's site, else its host.
        assert_eq!(
            site(
                "https://example.org/a",
                Some("Example"),
                Some("example.org")
            )
            .as_deref(),
            Some("Example")
        );
        assert_eq!(
            site("https://example.org/a", None, Some("example.org")).as_deref(),
            Some("example.org")
        );
    }
    /// A card's facts: its official API's fields, then the also-on sources', each value once.
    #[test]
    fn document_and_source_facts_merge() {
        let map = |pairs: &[(&str, &str)]| {
            Some(
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )
        };
        assert_eq!(
            merge_facts(
                map(&[("citation", "1 CFR 2"), ("isrc", "A")]),
                map(&[("isrc", "A; B"), ("mbid", "m")])
            ),
            map(&[("citation", "1 CFR 2"), ("isrc", "A; B"), ("mbid", "m")])
        );
        assert_eq!(merge_facts(None, None), None);
    }
    /// A range header is read without overflow: the largest last byte means "to the end".
    #[test]
    fn byte_ranges_never_overflow() {
        let len = 100;
        assert!(matches!(
            byte_range("bytes=0-18446744073709551615", len),
            Range::Bytes(0, 100)
        ));
        assert!(matches!(
            byte_range("bytes=18446744073709551615-", len),
            Range::Unsatisfiable
        ));
        assert!(matches!(
            byte_range("bytes=-18446744073709551615", len),
            Range::Bytes(0, 100)
        ));
        assert!(matches!(
            byte_range("bytes=10-19", len),
            Range::Bytes(10, 20)
        ));
        assert!(matches!(
            byte_range("bytes=20-10", len),
            Range::Unsatisfiable
        ));
        assert!(matches!(byte_range("bytes=0-1,5-6", len), Range::Ignored));
        assert!(matches!(byte_range("items=0-1", len), Range::Ignored));
    }
    /// A cursor reads its rank back bit for bit: one ULP high, the next page repeats this one.
    #[test]
    fn a_search_cursor_keeps_its_rank_exactly() {
        let template = SimpleHmac::<blake3::Hasher>::new_from_slice(&[7; 32]).unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..10_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let score = (seed >> 11) as f64 / (1u64 << 53) as f64 * (-((seed % 40) as f64)).exp();
            let cursor = PageCursor {
                score,
                id: "0".repeat(32),
                at: Utc::now(),
                filter: String::new(),
            };
            let read = PageCursor::decode(&cursor.encode(&template).unwrap(), &template)
                .unwrap_or_else(|_| panic!("{score}"));
            assert_eq!(read.score.to_bits(), score.to_bits(), "{score}");
        }
    }
}
