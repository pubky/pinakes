//! The extras of a card built from a catalogue card that are read from other services, in the
//! background, and kept in the stored card: its Wikipedia article's summary as its description,
//! credited to Wikipedia, and for a DOI the landing pages its registry names, so the publisher's
//! page that cites the DOI joins its group as it joins a fetched DOI card's (`groups::evidence`; no
//! catalogue names those pages). Also on needs nothing here: the card's save queues its also-on
//! sources as any saved card's.
//!
//! A read is due when the card is built from a card or an article it has no summary of yet, or
//! for a DOI whose landing pages it doesn't hold (`join`), and when someone opens it after
//! [`KEEP`] (`opened`). Only a stored card has extras: a read of a card nobody shared asks no
//! other service.
use super::join::CardRow;
use crate::{
    group_keys::GroupKey,
    model::{CreditField, CreditProvider, ResourceMeta},
    resolver::egress::Egress,
    wikimedia::Found,
};
use anyhow::Result;
use sqlx::{PgPool, Postgres, Transaction};

/// How long a summary read is kept before opening the card reads it again.
pub const KEEP: std::time::Duration = std::time::Duration::from_secs(30 * 86400);
/// The longest wait after a read that failed for a while.
const MAX_RETRY_SECS: u64 = 86400;

/// The Wikipedia article whose summary a card takes: its own link when that is an article (a
/// Wikidata card's), else the article its details name (`details.wikipedia`).
pub fn article(card: &CardRow) -> Option<String> {
    [Some(card.uri.as_str()), card.article.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|uri| crate::wikipedia::parse(uri).map(|a| a.canonical))
}
/// Mark `id`'s extras due now: its card was built from a card or an article it has no summary
/// of (`article`: the one it takes, if any), or for a DOI without its landing pages. A read of the
/// same article within [`KEEP`] (it found no summary, or no landing page) is not asked again,
/// unless it ended after `since`: the card was built from the row as it was then, without what
/// that read wrote.
pub(crate) async fn mark(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    article: Option<&str>,
    since: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    sqlx::query("INSERT INTO catalogue_extras(resource_id,due_at,article) VALUES($1,now(),$2) ON CONFLICT (resource_id) DO UPDATE SET due_at=now(),attempts=0,article=excluded.article
        WHERE catalogue_extras.article IS DISTINCT FROM excluded.article OR catalogue_extras.read_at IS NULL OR catalogue_extras.due_at IS NOT NULL OR catalogue_extras.read_at<now()-$3*interval '1 second' OR catalogue_extras.read_at>=$4")
        .bind(id)
        .bind(article)
        .bind(KEEP.as_secs() as f64)
        .bind(since)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
/// Someone opened `id`, a card built from a catalogue card: its extras are read again when the
/// last read is older than [`KEEP`] and none is due. Writes nothing (no row lock) when none is
/// due. Whether one was marked.
pub async fn opened(pool: &PgPool, id: &str) -> Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO catalogue_extras(resource_id,due_at) SELECT id,now() FROM resource WHERE id=$1 AND catalogue_card IS NOT NULL AND NOT EXISTS(SELECT 1 FROM catalogue_extras WHERE resource_id=$1) ON CONFLICT (resource_id) DO NOTHING",
    )
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    if inserted > 0 {
        return Ok(true);
    }
    Ok(sqlx::query(
        "UPDATE catalogue_extras SET due_at=now(),attempts=0 WHERE resource_id=$1 AND due_at IS NULL AND (read_at IS NULL OR read_at<now()-$2*interval '1 second')",
    )
    .bind(id)
    .bind(KEEP.as_secs() as f64)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}
/// Keep in `doc`, built again from its card, the summary `stored` (the card before) took.
pub fn keep_summary(doc: &mut ResourceMeta, stored: &ResourceMeta) {
    if stored.description.is_none() {
        return;
    }
    doc.description = stored.description.clone();
    doc.credits.retain(|c| c.field != CreditField::Description);
    doc.credits.extend(
        stored
            .credits
            .iter()
            .filter(|c| c.field == CreditField::Description)
            .cloned(),
    );
    if let (Some(c), Some(s)) = (doc.catalogue.as_mut(), stored.catalogue.as_ref()) {
        c.summary = s.summary.clone();
    }
}
/// Keep in `doc`, the card of a DOI built again, the landing pages its registry named, as `stored`
/// (the card before, fetched or built) holds them: they are the DOI's, whichever card it is built
/// from. Whether there are any.
pub(crate) fn keep_landing(doc: &mut ResourceMeta, stored: &ResourceMeta) -> bool {
    let pages: Vec<GroupKey> = stored
        .group_keys
        .iter()
        .filter(|k| k.basis == "registry")
        .cloned()
        .collect();
    !pages.is_empty() && set_landing(doc, pages)
}
/// Give `doc` the landing pages `pages` in place of its own; not when it would not fit. Whether
/// it holds them.
fn set_landing(doc: &mut ResourceMeta, pages: Vec<GroupKey>) -> bool {
    let mut with = doc.clone();
    with.group_keys = pages;
    let Some(with) = super::join::fit(with) else {
        return false;
    };
    *doc = with;
    true
}
/// `doc` with its description the summary `text` of `article`, credited by `credit` unless the
/// card's own link is the article (then the text is the link's own); `None` when it is no card
/// built from a catalogue card, the text carries a credential, or the card would not fit.
fn with_summary(
    doc: &ResourceMeta,
    text: String,
    credit: crate::model::Credit,
    article: &str,
) -> Option<ResourceMeta> {
    doc.catalogue.as_ref()?;
    if crate::capability::contains_credential(&text) {
        return None;
    }
    let mut doc = doc.clone();
    let own = crate::wikipedia::parse(&doc.url).map(|a| a.canonical) == Some(article.to_owned());
    doc.description = Some(text);
    doc.credits.retain(|c| c.field != CreditField::Description);
    if !own && credit.provider == CreditProvider::Wikipedia {
        doc.credits.push(credit);
    }
    if let Some(c) = doc.catalogue.as_mut() {
        c.summary = Some(article.to_owned());
    }
    let own_uri = doc.url.clone();
    crate::capability::strip_document(&mut doc, &own_uri).ok()?;
    doc.validate(&[]).ok()?;
    Some(doc)
}

/// Read the landing pages the registry of `link` names, when it is a DOI, into `id`'s card in
/// place of those it holds.
async fn landing(pool: &PgPool, egress: &Egress, id: &str, link: &str) -> Result<()> {
    if crate::links::doi(link).is_none() {
        return Ok(());
    }
    let pages = crate::resolver::cards::doi_landing(egress, link).await?;
    crate::changes::rewrite(
        pool,
        id,
        || async { anyhow::Ok(()) },
        |doc, ()| {
            // Fetched meanwhile, it holds its own.
            doc.catalogue.is_some() && doc.group_keys != pages && set_landing(doc, pages)
        },
    )
    .await?;
    Ok(())
}

/// A card whose extras are due.
#[derive(sqlx::FromRow)]
struct Due {
    id: String,
    attempts: i32,
    due_at: chrono::DateTime<chrono::Utc>,
    /// Its own link.
    link: String,
    /// The link of the catalogue card it is built from, if it still is, and the Wikipedia article
    /// that card's details name.
    uri: Option<String>,
    named: Option<String>,
}
/// Read the extras of up to `limit` cards that are due, through `egress` (paced and cached as
/// every request), of the cards built from a catalogue that is on (`catalogues`, those joined):
/// a card of a catalogue that is off is read from no service (the start's sweep then gives it
/// back to the fetch queue, its extras with it). A card no longer built from a catalogue card loses
/// its row. A read that failed, or whose write failed, is tried again later, backing off to a day;
/// the others go on. With no catalogue on, nothing is read, not even the database. The rows read.
pub async fn run_due(
    pool: &PgPool,
    egress: &Egress,
    catalogues: &[&str],
    limit: i64,
) -> Result<usize> {
    if catalogues.is_empty() {
        return Ok(0);
    }
    let due: Vec<Due> = sqlx::query_as(
        "SELECT e.resource_id AS id,e.attempts,e.due_at,r.uri AS link,c.uri,c.details->>'wikipedia' AS named FROM catalogue_extras e JOIN resource r ON r.id=e.resource_id LEFT JOIN catalogue_card c ON c.id=r.catalogue_card WHERE e.due_at<=now() AND NOT r.suppressed AND (c.id IS NULL OR c.catalogue=ANY($2)) ORDER BY e.due_at,e.resource_id LIMIT $1",
    )
    .bind(limit)
    .bind(catalogues)
    .fetch_all(pool)
    .await?;
    for Due {
        id,
        attempts,
        due_at,
        link,
        uri,
        named,
    } in &due
    {
        if uri.is_none() {
            // No longer built from a card.
            sqlx::query("DELETE FROM catalogue_extras WHERE resource_id=$1")
                .bind(id)
                .execute(pool)
                .await?;
            continue;
        }
        let page = [uri.as_deref(), named.as_deref()]
            .into_iter()
            .flatten()
            .find_map(|u| crate::wikipedia::parse(u).map(|a| a.canonical));
        let found = match &page {
            Some(page) => crate::music_enrichment::article_summary(egress, page).await,
            None => Found::Missing,
        };
        let written = match (found, page.clone()) {
            (Found::Value(text, credit), Some(page)) => crate::changes::rewrite(
                pool,
                id,
                || async { anyhow::Ok(()) },
                |doc, ()| match with_summary(doc, text, credit, &page) {
                    Some(with) => {
                        let changed = with.description != doc.description
                            || with.credits != doc.credits
                            || with.catalogue != doc.catalogue;
                        *doc = with;
                        changed
                    }
                    None => false,
                },
            )
            .await
            .map(|_| true),
            (Found::Unread, _) => Ok(false),
            _ => Ok(true),
        };
        let written = match written {
            Ok(true) => landing(pool, egress, id, link).await.map(|()| true),
            unread => unread,
        };
        match written {
            Ok(true) => {
                // Marked again meanwhile, by a build from the row as it was before: read again.
                sqlx::query("UPDATE catalogue_extras SET read_at=now(),due_at=NULL,attempts=0,article=$2 WHERE resource_id=$1 AND due_at=$3")
                    .bind(id)
                    .bind(&page)
                    .bind(due_at)
                    .execute(pool)
                    .await?;
            }
            failed => {
                // Unread (Wikipedia or the DOI's registry did not answer) or not written: counted,
                // read again later.
                crate::telemetry::catalogue_join_error("extras");
                if let Err(error) = failed {
                    tracing::warn!(resource_id = %id, kind = crate::resolver::error_class(&error), "a catalogue card's extras were not read or not written; they are read again later");
                }
                let wait = 60u64
                    .saturating_mul(1 << (*attempts).clamp(0, 12))
                    .min(MAX_RETRY_SECS);
                sqlx::query("UPDATE catalogue_extras SET attempts=attempts+1,due_at=now()+$2*interval '1 second' WHERE resource_id=$1")
                    .bind(id)
                    .bind(wait as f64)
                    .execute(pool)
                    .await?;
            }
        }
    }
    Ok(due.len())
}
