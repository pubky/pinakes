//! The episodes route, and a show's episodes on its card.
use super::*;
use crate::episodes::{
    is_show, older, stored, with_ids, Episode, EpisodePage, EpisodeQuery, KEPT, ON_CARD, PAGE,
};

#[utoipa::path(get,path="/v1/resources/{id}/episodes",operation_id="list_episodes",tag="Media",params(("id"=String,Path),EpisodeQuery),responses((status=200,body=EpisodePage,description="A page of episodes"),(status=400,description="Invalid resource ID, limit, offset or q"),(status=404,description="Resource not found"),(status=451,description="The item was taken down on this instance")),description="A podcast show's latest episodes as its feed lists them, newest first: the latest 1000, in pages of at most 20 (`offset`, `next_offset`; `truncated` when its feed lists older ones than the list holds), optionally only those whose name holds `q` (any letter case), each with its episode's link (its feed item, which resolves to its PodcastEpisode card, or the link of the publisher's own episode card), its other links (`aliases`), date and public stream. The show's own list, else, for a card that is a show, that of a member of its group which has one (an Apple Podcasts show grouped with its feed). A known resource that is no show, or no longer one, or whose feed was not read yet, returns an empty list.")]
pub async fn list(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<EpisodeQuery>,
) -> Result<axum::Json<EpisodePage>, ApiError> {
    if !crate::model::valid_id(&id) {
        return Err(ApiError::bad("invalid resource ID"));
    }
    crate::suppression::refuse(&state.pool, &id).await?;
    let limit = q.limit.unwrap_or(PAGE);
    if !(1..=PAGE).contains(&limit) {
        return Err(ApiError::bad("limit must be 1–20"));
    }
    let offset = q.offset.unwrap_or(0);
    if offset > KEPT {
        return Err(ApiError::bad("offset must be 0–1000"));
    }
    if q.q.as_ref().is_some_and(|t| t.len() > 256) {
        return Err(ApiError::bad("q is at most 256 bytes"));
    }
    // Folded as Rust folds letter case (`str::to_lowercase`), whatever the database's locale.
    let wanted =
        q.q.as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase);
    let root: Option<(String, Vec<String>, String)> = sqlx::query_as("SELECT r.id,coalesce(r.type_path,'{}'),r.status FROM resource r WHERE r.id=coalesce((SELECT root_id FROM resource_alias WHERE alias_id=$1),$1)")
        .bind(&id)
        .fetch_optional(&state.pool)
        .await?;
    let Some((root, type_path, status)) = root else {
        return Err(ApiError(
            axum::http::StatusCode::NOT_FOUND,
            "resource not found".into(),
        ));
    };
    // A group member's list stands in for a show's own only: a card cleared, missing or no show
    // lists nothing, whatever its group has. (`type_path` is null for an OpenStreetMap place,
    // whose card lives in `osm_place`: no show, read as an empty path.)
    let show = is_show(&type_path, &status);
    let asked = [(root, show)];
    let truncated = older(&state.pool, &asked)
        .await?
        .into_iter()
        .any(|(_, older)| older);
    let mut items: Vec<Episode> = match &wanted {
        // The page alone, paged in the query.
        None => stored(&state.pool, &asked, offset, limit + 1, false)
            .await?
            .into_iter()
            .map(|(_, e)| e)
            .collect(),
        // The whole stored list (at most `KEPT` rows), matched and paged here.
        Some(w) => stored(&state.pool, &asked, 0, KEPT, false)
            .await?
            .into_iter()
            .map(|(_, e)| e)
            .filter(|e| {
                e.name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(w.as_str()))
            })
            .skip(offset)
            .take(limit + 1)
            .collect(),
    };
    let next_offset = (items.len() > limit).then(|| {
        items.truncate(limit);
        offset + limit
    });
    with_ids(&state.pool, items.iter_mut()).await?;
    crate::suppression::strip_episodes(&state.pool, &mut items).await?;
    Ok(axum::Json(EpisodePage {
        items,
        next_offset,
        truncated,
    }))
}

/// Fills `episodes` on the cards that are podcast shows ([`is_show`]): the first [`ON_CARD`] of
/// the list the route gives, those with a `stream` alone (an item without public audio or video
/// is left out). One query for every show card of a response, one more when any has episodes;
/// none for a response without a show. A show with no such episode, or whose feed was not read
/// yet, gets none (the field stays absent).
pub(super) async fn on_cards<'a>(
    pool: &sqlx::PgPool,
    cards: impl IntoIterator<Item = &'a mut Card>,
) -> Result<(), ApiError> {
    let mut shows: Vec<&mut Card> = cards
        .into_iter()
        .filter(|c| c.occurrence.is_none() && is_show(&c.type_path, &c.status))
        .collect();
    if shows.is_empty() {
        return Ok(());
    }
    let ids: Vec<(String, bool)> = shows.iter().map(|c| (c.id.clone(), true)).collect();
    let mut lists: Vec<(String, Episode)> = stored(pool, &ids, 0, ON_CARD, true).await?;
    with_ids(pool, lists.iter_mut().map(|(_, e)| e)).await?;
    for card in shows.iter_mut() {
        let list: Vec<Episode> = lists
            .iter()
            .filter(|(id, _)| *id == card.id)
            .map(|(_, e)| e.clone())
            .collect();
        card.episodes = (!list.is_empty()).then_some(list);
    }
    Ok(())
}
