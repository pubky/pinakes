//! The occurrence routes: a calendar feed's instances, for one feed or several.
use super::*;

#[derive(serde::Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
pub struct OccurrenceQuery {
    /// Inclusive start time; defaults to this feed's last accepted horizon start.
    pub from: Option<chrono::DateTime<chrono::Utc>>,
    pub to: Option<chrono::DateTime<chrono::Utc>>,
    #[param(minimum = 1, maximum = 500)]
    pub limit: Option<usize>,
    /// Signed keyset cursor, scoped to this resource and window; invalid after restart.
    pub cursor: Option<String>,
}
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct OccurrencePage {
    /// One card per occurrence, with `occurrence` naming the feed instance and its lifecycle.
    pub items: Vec<Card>,
    pub cursor: Option<String>,
}
#[derive(serde::Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OccurrenceLookup {
    /// Feed resource IDs; with `uris`, 1–500 together. An alias reads its root, an unknown ID
    /// adds nothing.
    pub resource_ids: Option<Vec<String>>,
    /// Feed links, read as `POST /v1/resources/lookup` reads them; an unknown link adds nothing.
    pub uris: Option<Vec<String>>,
    /// Inclusive start time (RFC 3339); defaults to the earliest accepted horizon start of these
    /// feeds.
    #[schema(format = DateTime)]
    pub from: Option<String>,
    #[schema(format = DateTime)]
    pub to: Option<String>,
    /// 1–500, default 100.
    #[schema(minimum = 1, maximum = 500)]
    pub limit: Option<usize>,
    /// Signed keyset cursor, scoped to these feeds and window; invalid after restart.
    pub cursor: Option<String>,
}
#[derive(serde::Serialize, serde::Deserialize)]
struct OccurrenceCursor {
    /// The resource ID, or a hash of the looked-up IDs.
    scope: String,
    from: chrono::DateTime<chrono::Utc>,
    to: Option<chrono::DateTime<chrono::Utc>>,
    at: chrono::DateTime<chrono::Utc>,
    feed: String,
    uid: String,
    rid: String,
}
impl OccurrenceCursor {
    fn encode(&self, key: &hmac::SimpleHmac<blake3::Hasher>) -> anyhow::Result<String> {
        Ok(seal(&serde_json::to_vec(self)?, key))
    }
    fn decode(s: &str, key: &hmac::SimpleHmac<blake3::Hasher>) -> Result<Self, ApiError> {
        open(s, 8192, key)
            .and_then(|payload| serde_json::from_slice(&payload).ok())
            .ok_or_else(|| ApiError::bad("invalid occurrence cursor"))
    }
}
#[utoipa::path(get,path="/v1/resources/{id}/occurrences",operation_id="list_occurrences",tag="Events",params(("id"=String,Path),OccurrenceQuery),responses((status=200,body=OccurrencePage,description="A page of calendar instances"),(status=400,description="Invalid window, limit or cursor"),(status=404,description="Resource not found"),(status=451,description="The item was taken down on this instance"),(status=429,description="Over the per-client budget: a page costs one unit for each started 50 of its `limit`"),(status=503,description="No turn of `limits.search_plain_reads` within `limits.search_heavy_wait_ms`, or its client runs half of them while others wait",headers(("Retry-After"=u64,description="Seconds to wait before asking again: 1")))),description="Calendar instances ordered by start, UID and recurrence ID. Inclusive window, default limit 100, maximum 500. Superseded keys are omitted.")]
pub async fn list(
    axum::extract::State(state): axum::extract::State<AppState>,
    client: Option<axum::Extension<super::ClientAddr>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<OccurrenceQuery>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    if !crate::model::valid_id(&id) {
        return Err(ApiError::bad("invalid occurrence id or limit"));
    }
    let limit = page_limit(q.limit)?;
    crate::suppression::refuse(&state.pool, &id).await?;
    // Its reads run under a batch lookup's turn (held to the end: a binding, not `_`).
    let _turn = match super::lookup_turn(&state, client.map(|c| c.0 .0), limit).await {
        Ok(turn) => turn,
        Err(answer) => return Ok(*answer),
    };
    let page = page(
        &state,
        std::slice::from_ref(&id),
        Some(id.clone()),
        q,
        limit,
    )
    .await?;
    page.map(|page| axum::Json(page).into_response())
        .ok_or_else(|| {
            ApiError(
                axum::http::StatusCode::NOT_FOUND,
                "resource not found".into(),
            )
        })
}
/// The rows of a page: `limit`, 100 without one, 1 to 500.
fn page_limit(limit: Option<usize>) -> Result<usize, ApiError> {
    let limit = limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return Err(ApiError::bad("invalid occurrence id or limit"));
    }
    Ok(limit)
}
#[utoipa::path(post,path="/v1/occurrences/lookup",operation_id="lookup_occurrences",tag="Events",request_body=OccurrenceLookup,responses((status=200,body=OccurrencePage,description="A page of calendar instances"),(status=400,description="1–500 valid IDs, a valid window, limit or cursor"),(status=429,description="Over the per-client budget: a lookup costs one unit for each started 50 of its feeds or of its `limit`, whichever is more"),(status=503,description="No turn of `limits.search_plain_reads` within `limits.search_heavy_wait_ms`, or its client runs half of them while others wait",headers(("Retry-After"=u64,description="Seconds to wait before asking again: 1")))),description="The calendar instances of several feeds in one time-ordered page: by start, then feed, UID and recurrence ID. Each card's `id` is its feed. The window and limits are those of `GET /v1/resources/{id}/occurrences`; unknown IDs add nothing.")]
pub async fn lookup(
    axum::extract::State(state): axum::extract::State<AppState>,
    client: Option<axum::Extension<super::ClientAddr>>,
    axum::Json(body): axum::Json<OccurrenceLookup>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let ids = lookup_ids(body.resource_ids, body.uris)?;
    let time = |t: Option<String>| {
        t.map(|t| chrono::DateTime::parse_from_rfc3339(&t).map(|t| t.to_utc()))
            .transpose()
            .map_err(|_| ApiError::bad("from and to must be RFC 3339"))
    };
    let query = OccurrenceQuery {
        from: time(body.from)?,
        to: time(body.to)?,
        limit: body.limit,
        cursor: body.cursor,
    };
    let limit = page_limit(query.limit)?;
    // Its reads run under the lookup's turn (held to the end: a binding, not `_`). One feed can
    // fill a page, so a lookup costs by the rows it may answer where they are more than its feeds.
    let entries = ids.len().max(limit);
    let _turn = match super::lookup_turn(&state, client.map(|c| c.0 .0), entries).await {
        Ok(turn) => turn,
        Err(answer) => return Ok(*answer),
    };
    let ids = crate::suppression::shown(&state.pool, ids).await?;
    let page = page(&state, &ids, None, query, limit).await?;
    Ok(axum::Json(page.unwrap_or(OccurrencePage {
        items: vec![],
        cursor: None,
    }))
    .into_response())
}
/// One page of the occurrences of `ids` (aliases read as their roots), ordered by start, feed,
/// UID and recurrence ID, at most `limit` ([`page_limit`] of `q`'s) of them; `None` when no ID
/// names a resource. `scope` binds the cursor; without
/// one, a hash of the resolved feeds does, so any spelling of the same feeds continues it.
async fn page(
    state: &AppState,
    ids: &[String],
    scope: Option<String>,
    q: OccurrenceQuery,
    limit: usize,
) -> Result<Option<OccurrencePage>, ApiError> {
    if [q.from, q.to]
        .iter()
        .flatten()
        .any(|t| crate::event::time::bounded(*t).is_none())
    {
        return Err(ApiError::bad("timestamp out of range"));
    }
    let cursor = q
        .cursor
        .as_deref()
        .map(|c| OccurrenceCursor::decode(c, &state.cursor_mac))
        .transpose()?;
    let (mut roots, horizon): (Vec<String>, Option<chrono::DateTime<chrono::Utc>>) = sqlx::query_as("SELECT coalesce(array_agg(r.id),'{}'),min(e.horizon_start) FROM resource r LEFT JOIN event_fetch e ON e.resource_id=r.id WHERE NOT r.suppressed AND r.id IN (SELECT DISTINCT coalesce(a.root_id,i) FROM unnest($1::text[]) i LEFT JOIN resource_alias a ON a.alias_id=i)").bind(ids).fetch_one(&state.pool).await?;
    if roots.is_empty() {
        return Ok(None);
    }
    roots.sort();
    let scope =
        scope.unwrap_or_else(|| blake3::hash(roots.concat().as_bytes()).to_hex()[..32].to_owned());
    if cursor.as_ref().is_some_and(|c| {
        c.scope != scope
            || q.from.is_some_and(|v| v != c.from)
            || q.to.is_some_and(|v| Some(v) != c.to)
    }) {
        return Err(ApiError::bad(
            "occurrence cursor belongs to another resource or window",
        ));
    }
    let from = cursor
        .as_ref()
        .map(|c| c.from)
        .or(q.from)
        .or(horizon)
        .unwrap_or_else(|| {
            chrono::Utc::now()
                .checked_sub_months(chrono::Months::new(state.config.event.months_back))
                .unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC)
        });
    let to = cursor.as_ref().and_then(|c| c.to).or(q.to);
    if to.is_some_and(|to| from > to) {
        return Err(ApiError::bad("invalid occurrence window"));
    }
    let values:Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('id',o.resource_id,'uri',r.uri,'host',r.host,'status',r.status,'type',o.document->>'type','name',o.name,'doc',o.document,'occurrence',jsonb_build_object('uid',o.uid,'recurrence_id',nullif(o.recurrence_id,''),'status',o.status),'start_at',o.start_at,'uid',o.uid,'rid',o.recurrence_id,'group',CASE WHEN $9 THEN group_hint(md5(jsonb_build_array(o.resource_id,o.uid,o.recurrence_id)::text)) END,'also_on',also_on(md5(jsonb_build_array(o.resource_id,o.uid,o.recurrence_id)::text),md5(jsonb_build_array(o.resource_id,o.uid,o.recurrence_id)::text),8,$9),'maybe_same',CASE WHEN $10 THEN same_event_hint(md5(jsonb_build_array(o.resource_id,o.uid,o.recurrence_id)::text),ARRAY(SELECT jsonb_array_elements_text(o.document->'type_path')),3) END) FROM event_occurrence o JOIN resource r ON r.id=o.resource_id WHERE o.resource_id=ANY($1) AND o.start_at>=$2 AND ($3::timestamptz IS NULL OR o.start_at<=$3) AND ($4::timestamptz IS NULL OR (o.start_at,o.resource_id,o.uid,o.recurrence_id)>($4,$5,$6,$7)) ORDER BY o.start_at,o.resource_id,o.uid,o.recurrence_id LIMIT $8").bind(&roots).bind(from).bind(to).bind(cursor.as_ref().map(|c|c.at)).bind(cursor.as_ref().map(|c|&c.feed)).bind(cursor.as_ref().map(|c|&c.uid)).bind(cursor.as_ref().map(|c|&c.rid)).bind((limit+1) as i64).bind(state.config.groups.enabled).bind(same_event(&state.config)).fetch_all(&state.pool).await?;
    let more = values.len() > limit;
    let values: Vec<Value> = values.into_iter().take(limit).collect();
    let cursor = if more {
        let last = values.last().expect("nonzero limit");
        Some(
            OccurrenceCursor {
                scope,
                from,
                to,
                at: serde_json::from_value(last["start_at"].clone())?,
                feed: last["id"].as_str().unwrap_or_default().into(),
                uid: last["uid"].as_str().unwrap_or_default().into(),
                rid: last["rid"].as_str().unwrap_or_default().into(),
            }
            .encode(&state.cursor_mac)?,
        )
    } else {
        None
    };
    let mut items: Vec<Card> = values.iter().map(card).collect::<Result<_, _>>()?;
    with_refs(&state.pool, items.iter_mut()).await?;
    Ok(Some(OccurrencePage { items, cursor }))
}
