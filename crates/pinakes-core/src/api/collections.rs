//! The collections route, and the count of collections on a card.
use super::*;
use crate::collections::{
    count_sql, pinned, push_page, push_pinned, uri, Collection, CollectionPage, CollectionQuery,
    PageCursor, PageRow, Pinned, COUNTED, DEFAULT_LIMIT, MAX_CURSOR, MAX_LIMIT,
};

/// Fills each card's `collections`: the collection posts holding its own link or one of its
/// [`ALIASES`](crate::collections::ALIASES) most recently collected aliases', each once, counted
/// up to [`COUNTED`]
/// (`count_sql`). One query for every card of a response.
pub(super) async fn count<'a>(
    pool: &PgPool,
    cards: impl IntoIterator<Item = &'a mut Card>,
) -> Result<(), ApiError> {
    let mut cards: Vec<&mut Card> = cards.into_iter().collect();
    let ids: Vec<String> = cards.iter().map(|c| c.id.clone()).collect();
    if ids.is_empty() {
        return Ok(());
    }
    let counts: Vec<(String, i64)> = sqlx::query_as(&count_sql())
        .bind(&ids)
        .bind(COUNTED)
        .fetch_all(pool)
        .await?;
    for card in cards.iter_mut() {
        card.collections = counts
            .iter()
            .find(|(id, _)| *id == card.id)
            .map_or(0, |(_, n)| *n);
    }
    Ok(())
}

#[utoipa::path(get,path="/v1/resources/{id}/collections",operation_id="list_collections",tag="Previews",params(("id"=String,Path,description="32 lowercase hex resource ID"),CollectionQuery),responses((status=200,body=CollectionPage,description="A page of collection posts"),(status=400,description="Invalid resource ID, viewer, limit or cursor"),(status=404,description="Resource not found"),(status=451,description="The item was taken down on this instance")),description="The public collection posts that hold this card's link, its own or an alias's, as Nexus indexed them: the viewer's own first when `viewer` is given (their 100 newest), then newest first. Each once, however many of the card's links it holds. A card's `collections` counts them. Private collections are never seen.")]
pub async fn list(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<CollectionQuery>,
) -> Result<axum::Json<CollectionPage>, ApiError> {
    if !crate::model::valid_id(&id) {
        return Err(ApiError::bad("invalid resource ID"));
    }
    crate::suppression::refuse(&state.pool, &id).await?;
    if q.viewer
        .as_deref()
        .is_some_and(|v| !crate::nexus::valid_author(v))
    {
        return Err(ApiError::bad("viewer must be a public key"));
    }
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(ApiError::bad("limit must be 1–100"));
    }
    let root: Option<String> = sqlx::query_scalar("SELECT r.id FROM resource r WHERE r.id=coalesce((SELECT root_id FROM resource_alias WHERE alias_id=$1),$1)")
        .bind(&id)
        .fetch_optional(&state.pool)
        .await?;
    let Some(root) = root else {
        return Err(ApiError(
            axum::http::StatusCode::NOT_FOUND,
            "resource not found".into(),
        ));
    };
    let cursor = q
        .cursor
        .as_deref()
        .map(|c| decode(c, &state.cursor_mac))
        .transpose()?;
    if cursor
        .as_ref()
        .is_some_and(|c| c.scope != root || c.viewer != q.viewer)
    {
        return Err(ApiError::bad(
            "cursor belongs to another resource or viewer",
        ));
    }
    // The first page reads the viewer's pinned window and the page from one snapshot; later
    // pages take the window from their cursor.
    let mut tx = state.pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let pinned = match (&q.viewer, &cursor) {
        (Some(_), Some(c)) => c.pinned.clone(),
        (Some(viewer), None) => {
            let mut sql = sqlx::QueryBuilder::new("");
            push_pinned(&mut sql, root.clone(), viewer.clone());
            pinned(sql.build_query_as().fetch_all(&mut *tx).await?)
        }
        (None, _) => Pinned::default(),
    };
    let mut sql = sqlx::QueryBuilder::new("");
    push_page(
        &mut sql,
        root.clone(),
        q.viewer.clone(),
        pinned.clone(),
        cursor.as_ref(),
        limit + 1,
    );
    let rows: Vec<PageRow> = sql.build_query_as().fetch_all(&mut *tx).await?;
    tx.commit().await?;
    // The page is the first `limit` places, and the cursor is the last of them.
    let more = rows.len() > limit;
    let rows = &rows[..rows.len().min(limit)];
    let cursor = match rows.last() {
        Some((own, at, author, path)) if more => Some(encode(
            &PageCursor {
                scope: root,
                viewer: q.viewer.clone(),
                own: *own,
                at: *at,
                author: author.clone(),
                path: path.clone(),
                pinned,
            },
            &state.cursor_mac,
        )?),
        _ => None,
    };
    let items = rows
        .iter()
        .map(|(_, at, author, path)| Collection {
            uri: uri(author, path),
            author: author.clone(),
            indexed_at: *at,
        })
        .collect();
    Ok(axum::Json(CollectionPage { items, cursor }))
}
fn encode(cursor: &PageCursor, key: &hmac::SimpleHmac<blake3::Hasher>) -> anyhow::Result<String> {
    // Bytes, not JSON: a path is its length and bytes, never escaped.
    Ok(seal(&postcard::to_allocvec(cursor)?, key))
}
fn decode(s: &str, key: &hmac::SimpleHmac<blake3::Hasher>) -> Result<PageCursor, ApiError> {
    open(s, MAX_CURSOR, key)
        .and_then(|payload| postcard::from_bytes(&payload).ok())
        .ok_or_else(|| ApiError::bad("invalid cursor"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cursor whose every field is as long as the API accepts (paths of
    /// `max_object_path_bytes`, of the characters JSON would escape six-fold or of four bytes
    /// each) fits the decoder's cap and reads back as it was written; anything longer, or not
    /// signed by this key, is refused.
    #[test]
    fn the_longest_cursor_fits_and_reads_back() {
        use hmac::KeyInit;
        let key = hmac::SimpleHmac::<blake3::Hasher>::new_from_slice(b"key").unwrap();
        let max = crate::config::IngestConfig::default().max_object_path_bytes;
        let at: DateTime<Utc> = "9999-12-31T23:59:59.999999Z".parse().unwrap();
        for unit in ["\u{1}", "\"", "𝄞"] {
            let path = unit.repeat(max / unit.len());
            assert_eq!(path.len(), max);
            let cursor = PageCursor {
                scope: "f".repeat(32),
                viewer: Some("z".repeat(52)),
                own: true,
                at,
                author: "z".repeat(52),
                path: path.clone(),
                pinned: Pinned {
                    top: Some(at),
                    boundary: Some((at, path)),
                },
            };
            let encoded = encode(&cursor, &key).unwrap();
            assert!(encoded.len() < 6_000, "{unit:?}: {}", encoded.len());
            let read = decode(&encoded, &key).unwrap();
            assert_eq!(encode(&read, &key).unwrap(), encoded);
            assert_eq!(read.pinned.boundary, cursor.pinned.boundary);
            let other = hmac::SimpleHmac::<blake3::Hasher>::new_from_slice(b"other").unwrap();
            assert!(decode(&encoded, &other).is_err());
        }
        assert!(decode(&"A".repeat(MAX_CURSOR + 1), &key).is_err());
    }
}
