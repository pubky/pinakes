//! The operator's suppression routes, and the public log (`crate::suppression`).
use super::*;
use crate::suppression::{self, Item, LogLine, Named, PublicLogLine, Reason, Source};

/// The most items or log lines of one page.
const PAGE_MAX: i64 = 500;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Suppress {
    uri: Option<String>,
    id: Option<String>,
    reason: Reason,
    /// Every member of the item's group too, each as an item of its own.
    #[serde(default)]
    group: bool,
}
#[derive(Serialize)]
pub(super) struct Items {
    items: Vec<Item>,
    /// `after` of the next page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListQuery {
    after: Option<String>,
    limit: Option<i64>,
}
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct LogQuery {
    /// The `cursor` of the page before.
    pub cursor: Option<i64>,
    /// 1 to 500, 100 without it.
    #[param(minimum = 1, maximum = 500)]
    pub limit: Option<i64>,
}
#[derive(Serialize)]
pub(super) struct Log {
    lines: Vec<LogLine>,
    cursor: Option<i64>,
}
#[derive(Serialize, ToSchema)]
pub struct PublicLog {
    /// Newest first.
    pub lines: Vec<PublicLogLine>,
    /// Older lines, when there are any.
    pub cursor: Option<i64>,
}
fn page_limit(limit: Option<i64>) -> Result<i64, ApiError> {
    match limit.unwrap_or(100) {
        limit @ 1..=PAGE_MAX => Ok(limit),
        _ => Err(ApiError::bad("limit must be 1–500")),
    }
}
/// An order's failure: 503 while other writers hold it off.
fn failed(error: anyhow::Error) -> ApiError {
    if error.is::<suppression::Busy>() {
        return ApiError(StatusCode::SERVICE_UNAVAILABLE, error.to_string());
    }
    error.into()
}
/// `POST /v1/suppressions` (admin listener only): take an item down ([`suppression::suppress`]).
pub(super) async fn suppress(
    State(state): State<AppState>,
    Json(body): Json<Suppress>,
) -> Result<Json<Items>, ApiError> {
    let named = match (body.uri, body.id) {
        (Some(uri), None) => {
            model::identity(&uri).map_err(|e| ApiError::bad(e.to_string()))?;
            Named::Uri(uri)
        }
        (None, Some(id)) if model::valid_id(&id) => Named::Id(id),
        (None, Some(_)) => return Err(ApiError::bad("invalid resource ID")),
        _ => return Err(ApiError::bad("supply exactly one of uri or id")),
    };
    let items = suppression::suppress(
        &state.pool,
        &named,
        Source::Operator,
        body.reason,
        body.group,
    )
    .await
    .map_err(failed)?;
    if items.is_empty() {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "no link has this ID; name it by its uri".into(),
        ));
    }
    Ok(Json(Items { items, next: None }))
}
/// `DELETE /v1/suppressions/{id}` (admin listener only): lift the operator's order
/// ([`suppression::lift`]). The item, which another source may still hold down.
pub(super) async fn lift(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Item>, ApiError> {
    if !model::valid_id(&id) {
        return Err(ApiError::bad("invalid resource ID"));
    }
    let item = suppression::lift(&state.pool, &Named::Id(id), Source::Operator)
        .await
        .map_err(failed)?
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "the operator has not suppressed this item".into(),
            )
        })?;
    state.wake.notify_waiters();
    Ok(Json(item))
}
/// `GET /v1/suppressions` (admin listener only): the items that are down, by ID.
pub(super) async fn list(
    State(state): State<AppState>,
    Query(q): Query<ListQuery>,
) -> Result<Json<Items>, ApiError> {
    let limit = page_limit(q.limit)?;
    let mut items = suppression::list(&state.pool, q.after.as_deref(), limit + 1).await?;
    let more = items.len() as i64 > limit;
    items.truncate(limit as usize);
    let next = items.last().filter(|_| more).map(|i| i.id.clone());
    Ok(Json(Items { items, next }))
}
async fn lines(state: &AppState, q: &LogQuery) -> Result<(Vec<LogLine>, Option<i64>), ApiError> {
    let limit = page_limit(q.limit)?;
    let mut lines = suppression::log_page(&state.pool, q.cursor, limit + 1).await?;
    let more = lines.len() as i64 > limit;
    lines.truncate(limit as usize);
    let cursor = lines.last().filter(|_| more).map(|l| l.seq);
    Ok((lines, cursor))
}
/// `GET /v1/suppressions/log` on the admin listener: every order and lift, with its item.
pub(super) async fn log(
    State(state): State<AppState>,
    Query(q): Query<LogQuery>,
) -> Result<Json<Log>, ApiError> {
    let (lines, cursor) = lines(&state, &q).await?;
    Ok(Json(Log { lines, cursor }))
}
#[utoipa::path(get,tag="Service",path="/v1/suppressions/log",operation_id="suppression_log",params(LogQuery),responses((status=200,body=PublicLog,description="A page of the log"),(status=400,description="Invalid cursor or limit"),(status=404,description="This instance does not publish its log (`api.suppression_log`)")),description="What this instance took down and why, newest first, without saying what the item was: no link, ID, title or name. An item that is down answers 451.")]
pub(super) async fn public_log(
    State(state): State<AppState>,
    Query(q): Query<LogQuery>,
) -> Result<Json<PublicLog>, ApiError> {
    if !state.config.api.suppression_log {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "this instance does not publish its suppression log".into(),
        ));
    }
    let (lines, cursor) = lines(&state, &q).await?;
    Ok(Json(PublicLog {
        lines: lines.into_iter().map(Into::into).collect(),
        cursor,
    }))
}
