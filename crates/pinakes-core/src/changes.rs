use crate::model::{ResourceMeta, Status};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::collections::BTreeSet;

pub const CLASSES: &[&str] = &[
    "created",
    "rescheduled",
    "relocated",
    "cancelled",
    "uncancelled",
    "renamed",
    "details",
    "deleted",
    "aliased",
];
/// Fetch clocks and body length are observations, not changes to the resource's facts.
pub fn normalize(doc: &ResourceMeta) -> Value {
    let mut value = serde_json::to_value(doc).expect("typed document");
    let object = value.as_object_mut().unwrap();
    object.remove("fetched_at");
    object.remove("ttl_secs");
    object.remove("warnings");
    // Which catalogue card (and version) a card is built from is bookkeeping, not a fact.
    object.remove("catalogue");
    if let Some(attrs) = object.get_mut("attributes").and_then(Value::as_object_mut) {
        attrs.remove("content_length");
    }
    // A post's likes, replies and reposts are what it had when read, as the fetch clock is. The
    // post it quotes is another author's words, which the history of this card never keeps: the
    // quoted post may be deleted or its author opt out, and this card's next read drops it.
    if let Some(post) = object.get_mut("post").and_then(Value::as_object_mut) {
        post.remove("counts");
        post.remove("quoted");
    }
    if let Some(aliases) = object.get_mut("aliases").and_then(Value::as_array_mut) {
        aliases.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        aliases.dedup();
    }
    value
}
#[derive(Debug, PartialEq, Eq)]
pub struct Diff {
    pub class: &'static str,
    pub fields: Vec<String>,
}
/// Whether the author of a post has not opted in to search (its `opted_out` fact).
fn opted_out(doc: &ResourceMeta) -> bool {
    doc.attributes.get("opted_out").is_some_and(|v| v == "true")
}
/// Whether a stored card is a social post found gone. Its document says so, whatever a failed
/// refresh set the row's status to since; gone wins over an opt-out the post had.
pub(crate) fn gone_social(doc: &ResourceMeta) -> bool {
    doc.status == Status::Missing && crate::resolver::cards::social(doc)
}
/// Whether a stored card keeps none of its post's text, nor do its spellings: a social post
/// found gone, or one whose author has not opted in to search.
pub(crate) fn scrubbed(doc: &ResourceMeta) -> bool {
    opted_out(doc) || gone_social(doc)
}
/// The one type of every gone social post's card, whatever the post was: its type was the
/// post's read too.
pub const GONE_POST_TYPE: &str = "SocialMediaPosting";
/// Whether `doc` has a gone social post's own type (`gone_card`): each source's social rule
/// accepts it, so the card stays known as a gone social post.
pub(crate) fn gone_post_type(doc: &ResourceMeta) -> bool {
    doc.status == Status::Missing && doc.type_name == GONE_POST_TYPE
}
/// What a gone social post's card keeps: nothing of the post. Only its link (URL, site, the
/// service the URL names), the source that read it, its status and when it was last read, with
/// the one type every gone post has (`GONE_POST_TYPE`). The source and that type are what keep
/// it known as a gone social post (`cards::social` reads only those), so a spelling that joins
/// it later is scrubbed too (`alias::assign`).
pub(crate) fn gone_card(doc: &ResourceMeta) -> ResourceMeta {
    let mut card = ResourceMeta {
        url: doc.url.clone(),
        site: doc.site.clone(),
        service: doc.service.clone(),
        source: doc.source.clone(),
        fetched_at: doc.fetched_at,
        ttl_secs: doc.ttl_secs,
        status: doc.status.clone(),
        ..Default::default()
    };
    card.set_type(GONE_POST_TYPE);
    card
}
/// Delete what the also-on lookups of `ids` found from their cards: facts, keys and links. The
/// rows deleted.
async fn forget_derived(tx: &mut Transaction<'_, Postgres>, ids: &[String]) -> Result<u64> {
    let mut deleted = 0;
    for table in [
        "resource_fact",
        "resource_key",
        "derived_link",
        "link_release",
    ] {
        deleted += sqlx::query(&format!("DELETE FROM {table} WHERE resource_id=ANY($1)"))
            .bind(ids)
            .execute(&mut **tx)
            .await?
            .rows_affected();
    }
    Ok(deleted)
}
/// Drop a gone social post's also-on mark, which the write of its card just set: it runs no
/// lookups (`also_on`). Reextract and a failed refresh queue it again; the worker then skips it.
async fn unqueue_also_on(tx: &mut Transaction<'_, Postgres>, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM also_on_dirty WHERE resource_id=$1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
/// The most spellings one statement of `scrub_spellings` names.
const SPELLINGS_PER_STATEMENT: usize = 500;
/// Delete what spellings of a scrubbed post (`scrubbed`) kept of it, as when they were saved
/// before they became its aliases: every change line but the `aliased` one naming its root,
/// their stored cards (`{}`, as an OSM spelling's; an alias's card is never served, its root's
/// is) and what was derived from them (`forget_derived`). The caller holds the alias lock. The
/// rows changed.
pub(crate) async fn scrub_spellings(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[String],
) -> Result<u64> {
    let mut changed = 0;
    for ids in ids.chunks(SPELLINGS_PER_STATEMENT) {
        changed += sqlx::query(
            "DELETE FROM resource_change WHERE class<>'aliased' AND resource_id=ANY($1)",
        )
        .bind(ids)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        changed += sqlx::query("UPDATE resource SET name=NULL,category=NULL,point=NULL,doc='{}'::jsonb WHERE id=ANY($1) AND (doc<>'{}'::jsonb OR name IS NOT NULL)")
            .bind(ids)
            .execute(&mut **tx)
            .await?
            .rows_affected();
        changed += forget_derived(tx, ids).await?;
    }
    Ok(changed)
}
/// `scrub_spellings` of every alias of `root`, fetched SPELLINGS_PER_STATEMENT at a time from one
/// cursor over the root's index entries, so a post with very many spellings never holds them all
/// and its index entries are each read once. The caller holds the alias lock, so none joins or
/// leaves meanwhile. The rows changed.
async fn scrub_aliases_of(tx: &mut Transaction<'_, Postgres>, root: &str) -> Result<u64> {
    sqlx::query("DECLARE scrub_aliases NO SCROLL CURSOR FOR SELECT alias_id FROM resource_alias WHERE root_id=$1")
        .bind(root)
        .execute(&mut **tx)
        .await?;
    let mut changed = 0;
    loop {
        let ids: Vec<String> = sqlx::query_scalar(&format!(
            "FETCH FORWARD {SPELLINGS_PER_STATEMENT} FROM scrub_aliases"
        ))
        .fetch_all(&mut **tx)
        .await?;
        if ids.is_empty() {
            break;
        }
        changed += scrub_spellings(tx, &ids).await?;
    }
    sqlx::query("CLOSE scrub_aliases")
        .execute(&mut **tx)
        .await?;
    Ok(changed)
}
fn cancelled(v: &Value) -> bool {
    v["status"] == "missing" || v["event_status"] == "cancelled"
}
pub fn diff(before: Option<&Value>, after: Option<&Value>) -> Option<Diff> {
    let keys = before
        .into_iter()
        .chain(after)
        .filter_map(Value::as_object)
        .flat_map(|v| v.keys().cloned())
        .collect::<BTreeSet<_>>();
    let fields = keys
        .into_iter()
        .filter(|k| before.and_then(|v| v.get(k)) != after.and_then(|v| v.get(k)))
        .collect::<Vec<_>>();
    if fields.is_empty() {
        return None;
    }
    let class = match (before, after) {
        (None, _) => "created",
        (_, None) => "deleted",
        (Some(before), Some(after)) if !cancelled(before) && cancelled(after) => "cancelled",
        (Some(before), Some(after)) if cancelled(before) && !cancelled(after) => "uncancelled",
        _ if fields.iter().any(|k| matches!(k.as_str(), "start" | "end")) => "rescheduled",
        _ if fields
            .iter()
            .any(|k| matches!(k.as_str(), "location" | "venue" | "venue_id")) =>
        {
            "relocated"
        }
        _ if fields.iter().any(|k| k == "name") => "renamed",
        _ => "details",
    };
    Some(Diff { class, fields })
}
async fn lock_sequence(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    // Commit order must equal sequence order, or a cursor could skip an uncommitted lower seq.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(crate::locks::CHANGE_SEQUENCE)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
async fn snapshot(
    tx: &mut Transaction<'_, Postgres>,
    osm_type: &str,
    osm_id: i64,
    value: &Value,
) -> Result<Value> {
    let version: String = sqlx::query_scalar("SELECT md5($1::jsonb::text)")
        .bind(value)
        .fetch_one(&mut **tx)
        .await?;
    sqlx::query("UPDATE osm_place SET versions=versions || jsonb_build_object($3::text,$4::jsonb) WHERE osm_type=$1 AND osm_id=$2")
        .bind(osm_type).bind(osm_id).bind(&version).bind(value).execute(&mut **tx).await?;
    Ok(json!({"osm_id":format!("{osm_type}/{osm_id}"),"version":version}))
}
/// An occurrence key (`["<uid>","<recurrence id>"]`, as change lines, fetch state and group
/// units hold it) with its UID as it is stored (`event::stored_uid`): the key as written when
/// its UID holds no link that carries a credential. The recurrence id is kept as written,
/// whatever its JSON.
pub fn stored_key(key: &str) -> String {
    match serde_json::from_str::<(String, Value)>(key) {
        Ok((uid, rid)) if crate::capability::contains_credential(&uid) => {
            serde_json::to_string(&(crate::event::stored_uid(uid), rid))
                .unwrap_or_else(|_| key.to_owned())
        }
        _ => key.to_owned(),
    }
}
pub(crate) async fn append(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    source: &str,
    before: Option<Value>,
    after: Option<Value>,
    diff: Diff,
    occurrence: Option<&str>,
) -> Result<()> {
    // A change line names no credential but its resource's own link (`capability::strip`): the
    // link the resource is read by, never a `url` a stored document says.
    let own: String = sqlx::query_scalar("SELECT uri FROM resource WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .unwrap_or_default();
    let [before, after] = [before, after].map(|value| {
        value.map(|mut value| {
            crate::capability::strip::<Value>(&mut value, &own);
            value
        })
    });
    let osm = before
        .as_ref()
        .or(after.as_ref())
        .and_then(|v| v["osm_id"].as_str())
        .and_then(|v| crate::links::osm::parse_id(&format!("https://www.openstreetmap.org/{v}")));
    let (before, after) = if source == "osm" {
        let osm = osm.as_ref().context("OSM change missing identity")?;
        let before = match before {
            Some(v) => Some(snapshot(tx, &osm.osm_type, osm.id, &v).await?),
            None => None,
        };
        let after = match after {
            Some(v) => Some(snapshot(tx, &osm.osm_type, osm.id, &v).await?),
            None => None,
        };
        (before, after)
    } else {
        (before, after)
    };
    // A change line names its occurrence by the UID as it is stored (`stored_key`), whichever
    // writer passed the key.
    let occurrence = occurrence.map(stored_key);
    lock_sequence(tx).await?;
    sqlx::query("INSERT INTO resource_change(resource_id,class,fields,before,after,source,osm_type,osm_id,changed_at,occurrence_key) VALUES($1,$2,$3,$4,$5,$6,$7,$8,clock_timestamp(),$9)")
        .bind(id).bind(diff.class).bind(diff.fields).bind(before).bind(after).bind(source).bind(osm.as_ref().map(|o|&o.osm_type)).bind(osm.as_ref().map(|o|o.id)).bind(occurrence.as_deref()).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO source_state(source,change_totals) VALUES($1,jsonb_build_object($2::text,1)) ON CONFLICT(source) DO UPDATE SET change_totals=source_state.change_totals || jsonb_build_object($2::text,coalesce((source_state.change_totals->>$2)::bigint,0)+1)")
        .bind(source).bind(diff.class).execute(&mut **tx).await?;
    Ok(())
}
/// Rewrite a stored card in place by `change` (whether it changed it), given what `read` reads
/// once the card's row is locked, with its change line like any save's, and nothing else: its schedule stays (a final or dead-lettered card stays so). An
/// OSM place's card is never rewritten. Whether it was.
pub(crate) async fn rewrite<T, F: std::future::Future<Output = Result<T>>>(
    pool: &PgPool,
    id: &str,
    read: impl FnOnce() -> F,
    change: impl FnOnce(&mut ResourceMeta, T) -> bool,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Shared).await?;
    let rewritten = rewrite_within(&mut tx, id, read, change).await?;
    tx.commit().await?;
    Ok(rewritten)
}
/// [`rewrite`] inside a transaction of the caller's, which took the write order
/// (`store::lock_writers`) first and locks no row after this: the change line comes last.
pub(crate) async fn rewrite_within<T, F: std::future::Future<Output = Result<T>>>(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    read: impl FnOnce() -> F,
    change: impl FnOnce(&mut ResourceMeta, T) -> bool,
) -> Result<bool> {
    let row = sqlx::query("SELECT coalesce(r.resolver,r.doc->>'source','') AS source,r.doc FROM resource r WHERE r.id=$1 AND r.osm_id IS NULL AND r.doc IS NOT NULL FOR NO KEY UPDATE OF r")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(row) = row else { return Ok(false) };
    let source: String = row.try_get("source")?;
    let Ok(mut doc) = serde_json::from_value::<ResourceMeta>(row.try_get("doc")?) else {
        return Ok(false);
    };
    // What the change depends on, read now that the row is locked: a writer that changed it
    // before this lock (a save, a source's run, which lock the row too) is seen.
    let read = read().await?;
    let before = normalize(&doc);
    if !change(&mut doc, read) {
        return Ok(false);
    }
    let after = normalize(&doc);
    // The columns read from the card follow it (`store::write_document`).
    sqlx::query("UPDATE resource SET doc=$2,name=$3,type=$4,type_path=$5 WHERE id=$1")
        .bind(id)
        .bind(serde_json::to_value(&doc)?)
        .bind(&doc.name)
        .bind(&doc.type_name)
        .bind(&doc.type_path)
        .execute(&mut **tx)
        .await?;
    if let Some(diff) = diff(Some(&before), Some(&after)) {
        append(tx, id, &source, Some(before), Some(after), diff, None).await?;
    }
    Ok(true)
}
/// Clear a resource's card for good: its document becomes an empty one with status `error`,
/// the change is recorded like any other, and the resource is final with `last_error` (a page
/// too complex to parse). Unlike `save`, nothing of the old card is kept: no drift guard holds
/// it, and no retained snapshot. `pinakesd reextract` revives the resource.
pub async fn clear(pool: &PgPool, id: &str, generation: i64, last_error: &str) -> Result<()> {
    // Its venues stay held (`hold_venues`): the empty card names none.
    hold_venues(pool, &[id.to_owned()], &[]).await?;
    let mut tx = pool.begin().await?;
    crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Shared).await?;
    let row = sqlx::query("SELECT r.uri,r.resolver,r.doc AS accepted FROM resource r WHERE r.id=$1 AND r.generation=$2 AND r.osm_id IS NULL FOR NO KEY UPDATE OF r")
        .bind(id)
        .bind(generation)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(row) = row else { return Ok(()) };
    let uri: String = row.try_get("uri")?;
    let source = row
        .try_get::<Option<String>, _>("resolver")?
        .unwrap_or_default();
    let mut doc = ResourceMeta::new(&uri, &source, 0);
    doc.status = Status::Error;
    let before = row
        .try_get::<Option<Value>, _>("accepted")?
        .and_then(|v| serde_json::from_value::<ResourceMeta>(v).ok())
        .map(|d| normalize(&d));
    let after = normalize(&doc);
    crate::store::write_document(&mut tx, id, generation, &doc).await?;
    sqlx::query(
        "UPDATE resource SET last_error=$3,attempts=attempts+1 WHERE id=$1 AND generation=$2",
    )
    .bind(id)
    .bind(generation)
    .bind(last_error)
    .execute(&mut *tx)
    .await?;
    if let Some(diff) = diff(before.as_ref(), Some(&after)) {
        append(&mut tx, id, &source, before, Some(after), diff, None).await?;
    }
    tx.commit().await?;
    Ok(())
}
/// Whether a stored card says more than `plain`, a card of its link's shape alone: another name,
/// a description, an image, or a fact the plain card lacks.
fn says_more_than(stored: &Value, plain: &ResourceMeta) -> bool {
    stored["name"].as_str() != plain.name.as_deref()
        || stored["description"].is_string()
        || stored["image"].is_string()
        || stored["post"].is_object()
        || stored["attributes"]
            .as_object()
            .is_some_and(|facts| facts.keys().any(|k| !plain.attributes.contains_key(k)))
}
pub async fn save(
    pool: &PgPool,
    id: &str,
    generation: i64,
    doc: &ResourceMeta,
    cfg: &crate::config::QueueConfig,
) -> Result<()> {
    let bounded = crate::event::bound_instants(doc);
    let doc = bounded.as_ref().unwrap_or(doc);
    // Read before the document's copy below, which leaves out what is never stored.
    let withheld = doc.withheld;
    let shape_only = doc.shape_only;
    let backoff = doc.backoff;
    let backing = doc.backing;
    // Gone for good: a 404 or 410 (not a 451, a not-found without a status, or an object kept
    // without a card).
    let gone = !doc.withheld && matches!(doc.http_status, Some(404 | 410));
    let (episodes, episodes_older, episodes_cut, episodes_oldest_first, episodes_channel) = (
        doc.episodes.clone(),
        doc.episodes_older,
        doc.episodes_cut,
        doc.episodes_oldest_first,
        doc.episodes_channel.clone(),
    );
    let mut prepared = if let Some(container) = &doc.container {
        Some(
            crate::event::storage::prepare(pool, id, container, doc.fetched_at, doc.ttl_secs)
                .await?,
        )
    } else {
        None
    };
    let adapter_source = crate::event::adapters::definition(&doc.source).map(|d| d.id.as_str());
    if let (Some(plan), Some(source)) = (&mut prepared, adapter_source) {
        plan.source = source.into();
    }
    // A post whose author has not opted in to search keeps no text in its history: what was kept
    // before goes now, and its lines carry only their kind, fields and time.
    let opted_out = opted_out(doc);
    // The venues the stored card and its occurrences name, which this one may drop, and those it
    // names stay held (`hold_venues`).
    let named: Vec<String> = doc
        .event
        .venue
        .as_ref()
        .and_then(|v| v.resource_id.clone())
        .into_iter()
        .chain(prepared.iter().flat_map(|p| p.venues().map(str::to_owned)))
        .collect();
    hold_venues(pool, &[id.to_owned()], &named).await?;
    let mut tx = pool.begin().await?;
    crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Shared).await?;
    if opted_out || doc.status == Status::Missing {
        // It, or a social post found gone (known only from the stored card, read below), also
        // clears its aliases' rows, after its own.
        crate::alias::lock(&mut tx).await?;
    }
    let row=sqlx::query("SELECT r.*,CASE WHEN r.osm_id IS NULL THEN r.doc ELSE o.versions->r.osm_version END AS accepted FROM resource r LEFT JOIN osm_place o ON r.osm_type=o.osm_type AND r.osm_id=o.osm_id WHERE r.id=$1 AND r.generation=$2 FOR NO KEY UPDATE OF r")
        .bind(id).bind(generation).fetch_optional(&mut *tx).await?;
    let Some(row) = row else { return Ok(()) };
    let own: String = row.try_get("uri")?;
    let source = adapter_source
        .map(str::to_owned)
        .or(row.try_get::<Option<String>, _>("resolver")?)
        .unwrap_or_else(|| doc.source.clone());
    if matches!(
        doc.status,
        Status::Unreachable | Status::Error | Status::Pending
    ) {
        let attempt = row.try_get::<i32, _>("attempts")? as u32 + 1;
        sqlx::query("UPDATE resource SET status=$2,lease_until=NULL,priority_at=NULL,attempts=attempts+1,timeout_streak=0,dead_letter=$4,last_error='http_4xx',next_attempt_at=now()+$3*interval '1 second' WHERE id=$1")
            .bind(id).bind(doc.status.as_str()).bind(crate::queue::backoff(cfg,attempt) as f64).bind(attempt>=cfg.max_failures).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(());
    }
    let accepted: Option<Value> = row.try_get("accepted")?;
    // A never-observed object can be missing without having been created or cancelled.
    let before = accepted.filter(|v| v.get("type").is_some() && row.get::<bool, _>("ever_existed"));
    // A stored card this build cannot read (a field or a value it does not know) is no card to
    // keep or compare with: the new reading replaces it, where failing here would fail every
    // later save of the resource.
    let before = before.filter(|v| {
        let readable = serde_json::from_value::<ResourceMeta>(v.clone()).is_ok();
        if !readable {
            tracing::warn!(resource = %id, "the stored card does not read as a card; this reading replaces it");
        }
        readable
    });
    // Both drift guards read the stored row's type path, so a page cannot shed `Event` in the
    // same refresh to slip past either one: a page that lost its start for a fetch (a consent
    // wall, a date that failed to parse) keeps its card. A reading that decided the page is no
    // event, and says why (`not_event`: it lists several events, it is a work or a taxon), is a
    // re-interpretation, not a loss: it replaces the card, type and all.
    let stored_event = row
        .try_get::<Option<Vec<String>>, _>("type_path")?
        .is_some_and(|path| path.iter().any(|t| t == "Event"));
    let decided_no_event =
        doc.event.not_event.is_some() && !doc.type_path.iter().any(|t| t == "Event");
    if doc.status == Status::Ok
        && doc.start.is_none()
        && before.as_ref().is_some_and(|old| old["start"].is_string())
        && stored_event
        && !decided_no_event
    {
        crate::telemetry::set_outcome(crate::telemetry::last_fetch(), "drift");
        return Err(crate::resolver::RetryLater {
            class: "drift",
            seconds: 3600,
        }
        .into());
    }
    // A social site's wall on a refresh (its placeholder card, marked `blocked`) keeps the last
    // good card, as a wall on the web route does: a wall never replaces what was read. The card
    // stays as it is and is asked again after the refusals' backoff (`queue::refused`), never
    // counted toward dead letter, so it keeps refreshing (and is purged once its object is gone).
    // The placeholder is only for a link never read, or one whose stored card says no more than
    // its shape. A link found gone stays gone, also one never read whole (two 404s from the
    // start): a refusal says nothing about the object.
    let row_missing = row.try_get::<String, _>("status")? == Status::Missing.as_str();
    if doc.status == Status::Ok
        && doc.attributes.get("blocked").is_some_and(|b| b == "true")
        && (row_missing
            || before.as_ref().is_some_and(|old| {
                old["status"] == "missing"
                    || (old["status"] == "ok"
                        && old["attributes"]["blocked"] != "true"
                        && says_more_than(old, doc))
            }))
    {
        crate::telemetry::set_outcome(crate::telemetry::last_fetch(), "blocked");
        return Err(crate::resolver::RetryLater {
            class: "wall",
            seconds: 3600,
        }
        .into());
    }
    // The transient container is serde-skipped: copy only the small parent document,
    // without cloning thousands of already-prepared occurrence documents.
    let mut doc: ResourceMeta = serde_json::from_value(serde_json::to_value(doc)?)?;
    // A show's episodes ride with this reading (and whether its feed lists older ones); a stored
    // document retained below carries none.
    doc.episodes = episodes;
    doc.episodes_older = episodes_older;
    doc.episodes_cut = episodes_cut;
    doc.episodes_oldest_first = episodes_oldest_first;
    doc.episodes_channel = episodes_channel;
    if let Some(plan) = prepared.as_ref().filter(|p| !p.warnings.is_empty()) {
        doc.event.warnings.extend(plan.warnings.iter().cloned());
        doc.event.warnings.sort();
        doc.event.warnings.dedup();
        doc.event.warnings.truncate(16);
    }
    // A card of the link's shape alone (a page that answered without what its card reads) on a
    // stored card that says more is taken as a missing answer is: the stored card stays until a
    // second fresh fetch answers the same, `missing_ttl_secs` later, which stores the plain card.
    // A good read in between clears the observation. A link never read gets the plain card.
    let shapeless = shape_only
        && doc.status == Status::Ok
        && before
            .as_ref()
            .is_some_and(|stored| stored["status"] == "ok" && says_more_than(stored, &doc));
    let social_missing = doc.status == Status::Missing
        && before.as_ref().is_some_and(|v| {
            serde_json::from_value::<ResourceMeta>(v.clone())
                .ok()
                .as_ref()
                .is_some_and(crate::resolver::cards::social)
        });
    let app_missing = doc.status == Status::Missing
        && doc.source == "pubky"
        && crate::resolver::pubky_apps::known(&doc.url);
    if opted_out {
        sqlx::query("DELETE FROM resource_change WHERE resource_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // Spellings saved before they became aliases of this post kept its text too.
        scrub_aliases_of(&mut tx, id).await?;
    }
    if doc.status == Status::Missing || shapeless {
        let fetched = chrono::DateTime::from_timestamp_millis(doc.fetched_at)
            .context("invalid fetch time")?;
        let last: Option<chrono::DateTime<chrono::Utc>> = row.try_get("last_missing_at")?;
        let streak: i32 = row.try_get("missing_streak")?;
        let streak = if crate::resolver::cards::invalid_identifier(&doc.url) || withheld {
            2
        } else if last.is_some_and(|last| last >= fetched) {
            streak
        } else {
            streak + 1
        };
        sqlx::query("UPDATE resource SET missing_streak=$2,last_missing_at=greatest(last_missing_at,$3) WHERE id=$1")
            .bind(id)
            .bind(streak)
            .bind(fetched)
            .execute(&mut *tx)
            .await?;
        if streak < 2 {
            // Record the empty snapshot on this first parent observation too, so the
            // next observation confirms both the parent and its mutable occurrences.
            if let Some(plan) = &prepared {
                if crate::event::storage::apply(&mut tx, id, plan).await? == Some(true) {
                    if plan.exceeds_limit(0) {
                        plan.append_summary(&mut tx, id, None).await?;
                    } else {
                        plan.append_changes(&mut tx, id).await?;
                    }
                }
            }
            // One missing answer is not yet `missing`; a second fresh fetch confirms it. A link
            // with an accepted card keeps it meanwhile and is asked again after
            // `missing_ttl_secs`. One with none yet (a new preview, say) has nothing to keep and
            // shows only `pending`: it is asked again after the queue's first backoff, never an
            // hour later. Either wait is recorded (`missing_unconfirmed`), not charged.
            let retry = if before.is_some() {
                cfg.missing_ttl_secs.max(3600)
            } else {
                cfg.backoff_secs.max(1)
            };
            sqlx::query("UPDATE resource SET lease_until=NULL,priority_at=NULL,attempts=0,timeout_streak=0,last_error='missing_unconfirmed',refresh_at=now()+$2*interval '1 second',next_attempt_at=now()+$2*interval '1 second' WHERE id=$1").bind(id).bind(retry as f64).execute(&mut *tx).await?;
            crate::telemetry::resolution_deferred("missing_unconfirmed");
            tracing::info!(
                resource = %id,
                retry_secs = retry,
                shapeless,
                "a missing answer waits for its confirming fetch"
            );
            let retry = retry as f64;
            if source == "osm" {
                sqlx::query("UPDATE osm_place SET refresh_at=least(refresh_at,now()+$3*interval '1 second') WHERE osm_type=$1 AND osm_id=$2").bind(row.try_get::<Option<String>,_>("osm_type")?).bind(row.try_get::<Option<i64>,_>("osm_id")?).bind(retry).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            return Ok(());
        }
        if shapeless {
            // Confirmed: the plain card, stored as any card is, and the observation is over.
            sqlx::query("UPDATE resource SET missing_streak=0,last_missing_at=NULL,timeout_streak=0 WHERE id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        // The missing answer is confirmed. A gone social post keeps nothing of the post: its
        // change lines, what its spellings kept of it and its also-on results go now, never on
        // the one unconfirmed answer above, which may be a transient 404 for a post still there.
        if social_missing {
            sqlx::query("DELETE FROM resource_change WHERE resource_id=$1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            scrub_aliases_of(&mut tx, id).await?;
            forget_derived(&mut tx, &[id.to_owned()]).await?;
        }
        // A Pubky app's object without a card (withheld by its content, gone, or at a path its
        // profile leaves out) keeps nothing of its earlier card, in its document or in its
        // history: an unlisted room or a paused listing shows nothing it used to.
        if app_missing {
            sqlx::query("UPDATE resource_change SET before=NULL,after=NULL WHERE resource_id=$1 AND (before IS NOT NULL OR after IS NOT NULL)")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some(before) = before.as_ref().filter(|_| !app_missing && !shapeless) {
            let mut retained = before.clone();
            retained["fetched_at"] = json!(doc.fetched_at);
            retained["ttl_secs"] = json!(doc.ttl_secs);
            retained["status"] = json!("missing");
            doc = serde_json::from_value(retained)?;
            // A gone social post keeps nothing of the post (`gone_card`).
            if social_missing {
                doc = gone_card(&doc);
            }
        }
    } else {
        sqlx::query("UPDATE resource SET missing_streak=0,last_missing_at=NULL,timeout_streak=0 WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    doc.container = None;
    if let Some(plan) = &prepared {
        let applied = crate::event::storage::apply(&mut tx, id, plan).await?;
        if applied != Some(true) {
            sqlx::query("UPDATE resource SET lease_until=NULL,priority_at=NULL,dead_letter=coalesce($3,dead_letter),next_attempt_at=now()+$2*interval '1 second' WHERE id=$1").bind(id).bind(if applied==Some(false){plan.retry_secs as f64}else{doc.ttl_secs.max(3600) as f64}).bind((applied==Some(false)).then_some(plan.dead_letter)).execute(&mut *tx).await?;
            tx.commit().await?;
            return Ok(());
        }
    }
    if let Some(old) = before
        .as_ref()
        .and_then(|v| serde_json::from_value::<ResourceMeta>(v.clone()).ok())
    {
        let had_start = doc.start.is_some();
        crate::event::storage::preserve_venue(&mut doc, &old);
        // It may re-derive the times under the stored zone, after `bound_instants`.
        crate::event::clear_instants(&mut doc);
        // Agree with the drift guard above, and with the occurrence path, which keeps its stored
        // row: a start this late pass drops never replaces a storable stored start.
        if had_start
            && doc.start.is_none()
            && old.start.and_then(crate::event::time::bounded).is_some()
            && stored_event
            && !decided_no_event
        {
            crate::telemetry::set_outcome(crate::telemetry::last_fetch(), "drift");
            return Err(crate::resolver::RetryLater {
                class: "drift",
                seconds: 3600,
            }
            .into());
        }
    }
    let before = before
        .map(|v| serde_json::from_value::<ResourceMeta>(v).map(|d| normalize(&d)))
        .transpose()?;
    // The last step before the write: nothing stored names a credential but the resource's own
    // link, whatever put it in (this reading, a kept card, a preserved venue).
    crate::capability::strip_document(&mut doc, &own)?;
    // A social site's refusal stored as the card (`blocked`: a link never read, or one whose
    // stored card says no more than its shape) is read again after the refusals' backoff
    // (`queue::wall_backoff`), its streak kept in `timeout_streak` as a refusal that keeps a
    // stored card keeps it.
    let refusals = (doc.status == Status::Ok
        && doc.attributes.get("blocked").is_some_and(|b| b == "true"))
    .then(|| {
        let streak = if row.try_get::<Option<String>, _>("last_error")?.as_deref() == Some("wall") {
            row.try_get::<i32, _>("timeout_streak")?
        } else {
            0
        };
        anyhow::Ok(streak.saturating_add(1))
    })
    .transpose()?;
    if let Some(streak) = refusals {
        doc.ttl_secs = crate::queue::wall_backoff(streak as u32);
    }
    let after = normalize(&doc);
    let changed = diff(before.as_ref(), Some(&after));
    // The backoff rule's wait: the longest for a link found gone for good (two fresh reads agree,
    // as here), twice the last for a reading that found the card the same (a 304 included), the
    // base for one that changed it. Another missing answer keeps its wait, and a refused read
    // keeps the refusals' wait.
    if let Some(rule) = backoff.filter(|_| {
        !social_missing && refusals.is_none() && (gone || doc.status != Status::Missing)
    }) {
        doc.ttl_secs = if doc.status == Status::Missing {
            rule.gone()
        } else {
            let previous = row
                .try_get::<Value, _>("doc")?
                .get("ttl_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            rule.next(previous, before.is_some() && changed.is_none())
        };
    }
    doc.backing = backing;
    crate::store::write_document(&mut tx, id, generation, &doc).await?;
    if let Some(streak) = refusals {
        sqlx::query("UPDATE resource SET timeout_streak=$2,last_error='wall' WHERE id=$1")
            .bind(id)
            .bind(streak)
            .execute(&mut *tx)
            .await?;
    }
    if social_missing {
        unqueue_also_on(&mut tx, id).await?;
    }
    let diff =
        changed.filter(|_| !social_missing && (before.is_some() || doc.status != Status::Missing));
    if let Some(plan) = prepared
        .as_ref()
        .filter(|p| p.exceeds_limit(usize::from(diff.is_some())))
    {
        plan.append_summary(&mut tx, id, diff.as_ref()).await?;
    } else {
        if let Some(plan) = prepared {
            plan.append_changes(&mut tx, id).await?;
        }
        if let Some(diff) = diff {
            let (before, after) = if opted_out || app_missing {
                (None, None)
            } else {
                (before, Some(after))
            };
            append(&mut tx, id, &source, before, after, diff, None).await?;
        }
    }
    tx.commit().await?;
    // Grouping is derived work. Its failure must never roll back accepted facts or charge the resolver.
    crate::groups::reconcile(pool, id, &cfg.groups).await;
    Ok(())
}
/// Scrub what rows stored before a scrub ran still keep of posts gone or opted out
/// (`scrubbed`), in batches of 500 roots, as a save would have: a gone post's change lines and
/// also-on results are deleted, its card becomes `gone_card` and it is regrouped; an opted-out
/// post's lines lose their documents (its card stays, as a save leaves it); either one's aliases
/// keep nothing of it (`scrub_spellings`). A post both opted out and gone is gone. A gone post is
/// found by its stored card, also when a failed refresh set its row's status since. Run by
/// `pinakesd reextract`, as a post whose refetch fails never reaches `save`. The posts it
/// changed.
pub async fn scrub_stored(pool: &PgPool) -> Result<u64> {
    let (mut last, mut scrubbed_posts) = (String::new(), 0u64);
    loop {
        let rows: Vec<(String, Value)> = sqlx::query_as("SELECT r.id,r.doc FROM resource r WHERE r.id>$1 AND (r.status='missing' OR r.doc->>'status'='missing' OR r.doc->'attributes'->>'opted_out'='true') AND NOT EXISTS(SELECT 1 FROM resource_alias a WHERE a.alias_id=r.id) ORDER BY r.id LIMIT 500")
            .bind(&last)
            .fetch_all(pool)
            .await?;
        let Some((end, _)) = rows.last() else {
            return Ok(scrubbed_posts);
        };
        last = end.clone();
        let scrubbed_doc = |doc: Value| {
            serde_json::from_value::<ResourceMeta>(doc)
                .ok()
                .filter(scrubbed)
        };
        for (id, doc) in rows {
            if scrubbed_doc(doc).is_none() {
                continue;
            }
            let mut tx = pool.begin().await?;
            crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Shared).await?;
            crate::alias::lock(&mut tx).await?;
            // Read again under its lock: a save may have revived it since.
            let doc: Option<Value> =
                sqlx::query_scalar("SELECT doc FROM resource WHERE id=$1 FOR NO KEY UPDATE")
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(doc) = doc.and_then(scrubbed_doc) else {
                continue;
            };
            let ids = [id.clone()];
            let mut changed = if !gone_social(&doc) {
                sqlx::query("UPDATE resource_change SET before=NULL,after=NULL WHERE resource_id=$1 AND (before IS NOT NULL OR after IS NOT NULL)")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected()
            } else {
                let lines = sqlx::query("DELETE FROM resource_change WHERE resource_id=$1")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                let card = gone_card(&doc);
                let kept = serde_json::to_value(&card)?;
                let card = sqlx::query("UPDATE resource SET type=$3,type_path=$4,name=NULL,category=NULL,point=NULL,start_at=NULL,end_at=NULL,venue_id=NULL,doc=$2 WHERE id=$1 AND (doc IS DISTINCT FROM $2 OR name IS NOT NULL OR type IS DISTINCT FROM $3)")
                    .bind(&id)
                    .bind(&kept)
                    .bind(&card.type_name)
                    .bind(&card.type_path)
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                let derived = forget_derived(&mut tx, &ids).await?;
                crate::episodes::clear(&mut tx, &id).await?;
                unqueue_also_on(&mut tx, &id).await?;
                if card + derived > 0 {
                    // Its group was formed from the card it no longer has.
                    sqlx::query(
                        "INSERT INTO group_dirty(resource_id) VALUES($1) ON CONFLICT DO NOTHING",
                    )
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                }
                lines + card + derived
            };
            changed += scrub_aliases_of(&mut tx, &id).await?;
            tx.commit().await?;
            scrubbed_posts += u64::from(changed > 0);
        }
    }
}
/// Marks as held the venues `ids` name (a card's venue, its occurrences' venues) and `named`, as
/// the delete path marks what a deleted resource held: once its holder drops it, a venue keeps the
/// full grace counted from its creation, never the preview grace (`delete_orphan_batch`). Run
/// before a write that may drop them (a save, `clear`, a route's reset), outside its transaction:
/// each venue still unmarked is written alone, so no writer waits on another resource's row while
/// it holds its own.
pub(crate) async fn hold_venues(pool: &PgPool, ids: &[String], named: &[String]) -> Result<()> {
    // One set of IDs, read by the primary key: never a scan of every resource.
    let unmarked: Vec<String> = sqlx::query_scalar("SELECT r.id FROM resource r WHERE r.id IN (SELECT unnest($2::text[]) UNION SELECT venue_id FROM resource WHERE id=ANY($1) UNION SELECT venue_id FROM occurrence WHERE resource_id=ANY($1)) AND r.orphaned_at=r.created_at ORDER BY r.id")
        .bind(ids)
        .bind(named)
        .fetch_all(pool)
        .await?;
    for venue in unmarked {
        sqlx::query("UPDATE resource SET orphaned_at=created_at+interval '1 microsecond' WHERE id=$1 AND orphaned_at=created_at")
            .bind(venue)
            .execute(pool)
            .await?;
    }
    Ok(())
}
/// How long one cleanup run deletes for at most: it goes on until a batch comes back short or this
/// runs out, so cleanup keeps up with what the preview cap admits.
const CLEANUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(120);
/// The pause between two cleanup batches, so the writers waiting on the write order get in.
const CLEANUP_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);
/// Delete resources orphaned for `grace_days`. A derived child's grace counts from its link's
/// expiry, not from its creation: a lapsed link (a calendar that failed for a day, an event link
/// past its cap) keeps its child, and its row for a later revival, through the same grace. An
/// orphan a hint pass is reading or pairing (`same_recording::held`) is left for the next run, and
/// so is the rest of a run whose batch deadlocked twice.
/// For tests: the daemon's maintenance runs `delete_orphans_within`.
#[cfg(any(test, feature = "test-util"))]
pub async fn delete_orphans(pool: &PgPool, grace_days: u32) -> Result<u64> {
    delete_orphans_within(
        pool,
        grace_days,
        grace_days.saturating_mul(24),
        CLEANUP_CASCADE_ROWS,
        || false,
    )
    .await
}
/// `delete_orphans`' default bound on what one batch deletes (`limits.cleanup_cascade_rows`).
pub const CLEANUP_CASCADE_ROWS: i64 = 5000;
/// A derivation `d` that still holds its child: not lapsed past the grace ($1 days), from a parent
/// `p` that is not an orphan past it.
macro_rules! live_derivation {
    () => {
        "(d.expires_at IS NULL OR d.expires_at>now()-$1*interval '1 day') AND (p.orphaned_at IS NULL OR p.orphaned_at>=now()-$1*interval '1 day' OR EXISTS(SELECT 1 FROM effective_reference f WHERE f.resource_id=p.id))"
    };
}
/// What makes `r` an orphan past its grace ($1 days, $3 hours for one nothing ever referenced):
/// nothing references it, no live derivation or venue holds it, and no job leases it. A
/// derivation holds it as its child or as the child of one of its aliases: two probes, by
/// `resource_derivation_child_idx` and by `resource_alias_root_idx`, never one scan of every
/// derivation for each resource. The reference test is probed per resource (`OFFSET 0` keeps
/// it a subplan): as an anti join the view's branches cannot be read by resource, so a batch's
/// re-check would read every reference.
const ORPHAN: &str = concat!(
    "r.orphaned_at<now()-least($1*24,$3)*interval '1 hour' AND (r.orphaned_at=r.created_at OR r.orphaned_at<now()-$1*interval '1 day') AND NOT EXISTS(SELECT 1 FROM effective_reference f WHERE f.resource_id=r.id OFFSET 0) AND ",
    "NOT EXISTS(SELECT 1 FROM resource_derivation d JOIN resource p ON p.id=d.parent_id WHERE d.child_id=r.id AND ",
    live_derivation!(),
    ") AND NOT EXISTS(SELECT 1 FROM resource_alias a JOIN resource_derivation d ON d.child_id=a.alias_id JOIN resource p ON p.id=d.parent_id WHERE a.root_id=r.id AND ",
    live_derivation!(),
    ") AND NOT EXISTS(SELECT 1 FROM resource v WHERE v.venue_id=r.id) AND NOT EXISTS(SELECT 1 FROM occurrence o WHERE o.venue_id=r.id) AND (r.lease_until IS NULL OR r.lease_until<now())"
);
/// `delete_orphans`, with a resource nothing ever referenced (one only previewed) kept for
/// `preview_grace_hours` instead, at most `grace_days`. Such a resource still has the orphan time
/// it was created with; a reference clears it, and losing the last reference sets a later one.
/// A batch deletes at most `cascade_rows` rows (a resource and its occurrences), at least one
/// resource. Between two batches it stops once `stop` says so (the daemon shutting down).
pub async fn delete_orphans_within(
    pool: &PgPool,
    grace_days: u32,
    preview_grace_hours: u32,
    cascade_rows: i64,
    stop: impl Fn() -> bool,
) -> Result<u64> {
    // 100 to a transaction: every other writer waits while one holds the write order exclusively,
    // and goes in during the pause between two.
    let started = std::time::Instant::now();
    let mut deleted = 0;
    loop {
        // A batch that ends in a deadlock (a cycle the hints' locks do not cover, such as one
        // with a save) runs once more; a second leaves the rest for the next run.
        let batch = crate::hints::once_more_if_deadlocked("cleanup", || {
            delete_orphan_batch(pool, grace_days, preview_grace_hours, 100, cascade_rows)
        })
        .await;
        let (batch, more) = match batch {
            Err(error) if crate::hints::deadlocked(&error) => {
                tracing::warn!(error = %crate::resolver::log_error(&error), "orphan cleanup deadlocked twice; the rest waits for the next run");
                break;
            }
            batch => batch?,
        };
        deleted += batch;
        if !more || started.elapsed() >= CLEANUP_BUDGET || stop() {
            break;
        }
        tokio::time::sleep(CLEANUP_PAUSE).await;
    }
    Ok(deleted)
}
/// A batch's check under the write order: those of the picked candidates (`$2`) still orphans,
/// with their documents, locked. Their documents are read by ID too: a join alone cannot read
/// the document view's branches by ID, and would read every resource.
fn recheck_statement() -> String {
    format!("SELECT r.id,r.resolver,r.ever_existed,d.doc FROM resource r JOIN resource_document d ON d.id=r.id WHERE r.id=ANY($2) AND d.id=ANY($2) AND {ORPHAN} ORDER BY r.id FOR UPDATE OF r SKIP LOCKED")
}
/// One batch: the resources deleted, and whether more candidates may wait. The candidates are
/// found before any lock (the search walks every orphaned resource), then taken in turn while
/// what they delete with them (a feed's occurrences) stays within `cascade_rows`; under the locks
/// only those are checked again and deleted.
async fn delete_orphan_batch(
    pool: &PgPool,
    grace_days: u32,
    preview_grace_hours: u32,
    limit: i64,
    cascade_rows: i64,
) -> Result<(u64, bool)> {
    let candidates: Vec<(String, i64)> = sqlx::query_as(&format!(
        "SELECT r.id,(SELECT count(*) FROM occurrence o WHERE o.resource_id=r.id) FROM resource r WHERE {ORPHAN} LIMIT $2"
    ))
    .bind(grace_days as f64)
    .bind(limit)
    .bind(preview_grace_hours as f64)
    .fetch_all(pool)
    .await?;
    let mut picked = vec![];
    let mut cascade = 0;
    for (id, occurrences) in &candidates {
        let cost = 1 + occurrences;
        if !picked.is_empty() && cascade + cost > cascade_rows {
            break;
        }
        cascade += cost;
        picked.push(id.clone());
    }
    let more = candidates.len() as i64 == limit || picked.len() < candidates.len();
    if picked.is_empty() {
        return Ok((0, false));
    }
    let mut tx = pool.begin().await?;
    // The hints' write locks first (`hints::lock`, in this order, before the write order, so
    // saves are not held while the cleanup waits for a pass): no hint pass or sweep writes the
    // units, pairs and marks the batch deletes and refills meanwhile.
    crate::hints::lock(&mut tx, crate::locks::SAME_RECORDING).await?;
    crate::hints::lock(&mut tx, crate::locks::SAME_EVENT).await?;
    // Orphans are many resources' rows, and deleting them reaches their references, aliases and
    // links.
    crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Exclusive).await?;
    let rows = sqlx::query(&recheck_statement())
        .bind(grace_days as f64)
        .bind(&picked)
        .bind(preview_grace_hours as f64)
        .fetch_all(&mut *tx)
        .await?;
    // Their hint pairs cascade away with them. The hint rows are taken without waiting: an orphan
    // whose unit or pairs a hint pass holds is left for the next run (`same_recording::held`,
    // `same_event::held`). The recordings and units that named the others refill once the rows
    // are gone, in id order, so while the cleanup waits in a delete it holds none of their marks.
    let ids: Vec<String> = rows
        .iter()
        .map(|row| row.try_get("id"))
        .collect::<Result<_, _>>()?;
    let mut held = crate::same_recording::held(&mut tx, &ids).await?;
    held.extend(crate::same_event::held(&mut tx, &ids).await?);
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| !held.contains(&row.get::<String, _>("id")))
        .collect();
    let going: Vec<String> = rows.iter().map(|row| row.get("id")).collect();
    let recordings = crate::same_recording::namers_of(&mut tx, &going).await?;
    let units = crate::same_event::namers_of(&mut tx, &going).await?;
    for row in &rows {
        let id: String = row.try_get("id")?;
        let source: Option<String> = row.try_get("resolver")?;
        let doc: Value = row.try_get("doc")?;
        if let Some(doc) = serde_json::from_value::<ResourceMeta>(doc)
            .ok()
            .filter(|_| row.get::<bool, _>("ever_existed"))
        {
            let before = normalize(&doc);
            let change = diff(Some(&before), None).unwrap();
            // A post whose author opted out keeps no text in its history (`save`): its
            // `deleted` line carries its kind, fields and time only.
            let kept = (!opted_out(&doc)).then_some(before);
            append(
                &mut tx,
                &id,
                source.as_deref().unwrap_or("unknown"),
                kept,
                None,
                change,
                None,
            )
            .await?;
        }
        // What it held (its derived links and their alias roots, its venue, its occurrences'
        // venues) was never a preview: with its derivation and venue rows gone, a held resource
        // nothing referenced keeps the full grace from its creation, not the preview grace.
        sqlx::query("UPDATE resource SET orphaned_at=created_at+interval '1 microsecond' WHERE orphaned_at=created_at AND (id IN (SELECT child_id FROM resource_derivation WHERE parent_id=$1) OR id IN (SELECT a.root_id FROM resource_alias a JOIN resource_derivation d ON d.child_id=a.alias_id WHERE d.parent_id=$1) OR id=(SELECT venue_id FROM resource WHERE id=$1) OR id IN (SELECT venue_id FROM occurrence WHERE resource_id=$1))")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM resource WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    crate::same_recording::refill_namers(&mut tx, &recordings).await?;
    crate::same_event::refill_namers(&mut tx, &units).await?;
    tx.commit().await?;
    // A batch that deletes nothing (its candidates taken by writers meanwhile, or every one held
    // by a hint pass) ends the run: the next one finds them again, where this one would only find
    // the same candidates and take the write order again for them.
    Ok((rows.len() as u64, more && !going.is_empty()))
}
/// The change lines one retention transaction deletes. Fixed: it bounds how long the sequence
/// lock is held, whatever the backlog.
const RETAIN_BATCH: i64 = 10_000;
/// Delete change lines older than `days`, and those holding a value of a provider whose values
/// are kept for less (`CreditProvider::change_days_cap`) older than that cap; then the OSM versions and occurrences nothing
/// refers to any more.
pub async fn retain(pool: &PgPool, days: u32) -> Result<()> {
    // The change history is kept to its days even when an occurrence step fails.
    let occurrences = retain_occurrences(pool).await;
    // In batches, each a transaction: the sequence lock stops every writer's append while it is
    // held, so a long backlog (the first run after a long stop) lets writers in between two.
    loop {
        let mut tx = pool.begin().await?;
        lock_sequence(&mut tx).await?;
        // The sequence is the last lock a writer takes, so holding it this never waits for a
        // line a writer holds (an opted-out post deleting its history before it appends): those
        // lines go with that writer, or at the next run.
        let deleted = sqlx::query("DELETE FROM resource_change WHERE seq IN (SELECT seq FROM resource_change WHERE changed_at<now()-$1*interval '1 day' FOR UPDATE SKIP LOCKED LIMIT $2)")
            .bind(days as f64)
            .bind(RETAIN_BATCH)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        if deleted < RETAIN_BATCH as u64 {
            break;
        }
    }
    let mut tx = pool.begin().await?;
    lock_sequence(&mut tx).await?;
    // A line that holds a value of a provider whose values are kept for less goes after
    // that many days (`CreditProvider::change_days_cap`; TMDB's 120), whatever `days` says and
    // whether or not the provider's source is on now.
    for provider in crate::model::CreditProvider::FROM_FACTS {
        let Some(cap) = provider.change_days_cap().filter(|cap| *cap < days) else {
            continue;
        };
        sqlx::query("DELETE FROM resource_change WHERE seq IN (SELECT seq FROM resource_change r WHERE changed_at<now()-$1*interval '1 day' AND EXISTS(SELECT 1 FROM jsonb_array_elements(CASE jsonb_typeof(r.before->'credits') WHEN 'array' THEN r.before->'credits' ELSE '[]' END || CASE jsonb_typeof(r.after->'credits') WHEN 'array' THEN r.after->'credits' ELSE '[]' END) c WHERE c->>'provider'=$2) FOR UPDATE SKIP LOCKED)")
            .bind(cap as f64)
            .bind(provider.name())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    // Preserve any historical version still referenced by a retained change or accepted resource.
    // Lock candidate rows before inspecting references so a concurrent append cannot lose its snapshot.
    let mut tx = pool.begin().await?;
    let candidates = sqlx::query("SELECT osm_type,osm_id,doc,fetch_doc FROM osm_place WHERE (SELECT count(*) FROM jsonb_object_keys(versions))>1 FOR UPDATE SKIP LOCKED").fetch_all(&mut *tx).await?;
    for row in candidates {
        let kind: String = row.get("osm_type");
        let id: i64 = row.get("osm_id");
        let current = normalize(&serde_json::from_value(row.get("doc"))?);
        let fetched = row
            .get::<Option<Value>, _>("fetch_doc")
            .map(|value| serde_json::from_value(value).map(|doc| normalize(&doc)))
            .transpose()?;
        sqlx::query("WITH kept AS (SELECT coalesce(jsonb_object_agg(v.key,v.value),'{}'::jsonb) AS versions FROM osm_place o CROSS JOIN LATERAL jsonb_each(o.versions) v WHERE o.osm_type=$1 AND o.osm_id=$2 AND (v.key=md5($3::jsonb::text) OR v.key=md5($4::jsonb::text) OR EXISTS(SELECT 1 FROM resource r WHERE r.osm_type=o.osm_type AND r.osm_id=o.osm_id AND r.osm_version=v.key) OR EXISTS(SELECT 1 FROM resource r WHERE r.doc#>>'{venue,osm_id}'=o.osm_type||'/'||o.osm_id AND r.doc#>>'{venue,osm_version}'=v.key) OR EXISTS(SELECT 1 FROM occurrence x WHERE x.doc#>>'{venue,osm_id}'=o.osm_type||'/'||o.osm_id AND x.doc#>>'{venue,osm_version}'=v.key) OR EXISTS(SELECT 1 FROM resource_change c WHERE (c.before#>>'{venue,osm_id}'=o.osm_type||'/'||o.osm_id AND c.before#>>'{venue,osm_version}'=v.key) OR (c.after#>>'{venue,osm_id}'=o.osm_type||'/'||o.osm_id AND c.after#>>'{venue,osm_version}'=v.key)) OR EXISTS(SELECT 1 FROM resource_change c WHERE c.osm_type=o.osm_type AND c.osm_id=o.osm_id AND (c.before->>'version'=v.key OR c.after->>'version'=v.key)))) UPDATE osm_place o SET versions=k.versions FROM kept k WHERE o.osm_type=$1 AND o.osm_id=$2 AND o.versions IS DISTINCT FROM k.versions").bind(kind).bind(id).bind(current).bind(fetched).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    occurrences.map(|_| ())
}
/// Delete expired occurrences one resource at a time, in a save's order: the write order shared,
/// the resource's row, then its occurrences. Their triggers lock the owning resource's row, so
/// one statement over every resource would lock many resources' rows in an order of its own.
async fn retain_occurrences(pool: &PgPool) -> Result<u64> {
    let owners: Vec<String> = sqlx::query_scalar("SELECT DISTINCT o.resource_id FROM occurrence o JOIN event_fetch e ON e.resource_id=o.resource_id WHERE (o.status IN ('cancelled','superseded') OR o.start_at<e.horizon_start) AND coalesce(o.end_at,o.start_at)<now()-e.retention_days*interval '1 day' ORDER BY 1")
        .fetch_all(pool)
        .await?;
    let mut deleted = 0;
    for id in owners {
        let mut tx = pool.begin().await?;
        crate::store::lock_writers(&mut tx, crate::store::WriteOrder::Shared).await?;
        let found = sqlx::query("SELECT 1 FROM resource WHERE id=$1 FOR NO KEY UPDATE")
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
        if found.is_none() {
            continue;
        }
        deleted += sqlx::query("DELETE FROM occurrence o USING event_fetch e WHERE o.resource_id=$1 AND e.resource_id=$1 AND (o.status IN ('cancelled','superseded') OR o.start_at<e.horizon_start) AND coalesce(o.end_at,o.start_at)<now()-e.retention_days*interval '1 day'")
            .bind(&id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
    }
    Ok(deleted)
}
#[cfg(test)]
mod tests {
    use super::*;
    /// Every social card, of every type its source gives, has the one gone type once gone and
    /// stays known as a gone social post, so a spelling that joins it later is scrubbed.
    #[test]
    fn a_gone_social_card_has_one_type_and_stays_social() {
        let mut cards: Vec<ResourceMeta> = crate::sources::REGISTRY
            .iter()
            .flat_map(|source| {
                source.examples().iter().map(|example| {
                    let mut doc = ResourceMeta::new(example.uri, source.name(), 3600);
                    doc.set_type(example.card_type);
                    doc
                })
            })
            .collect();
        for (source, type_name) in [
            ("nostr", "Article"),
            ("activitypub", "CreativeWork"),
            ("pubky", "SocialMediaPosting"),
        ] {
            let mut doc = ResourceMeta::new("https://example.social/1", source, 3600);
            doc.set_type(type_name);
            cards.push(doc);
        }
        let mut social = Vec::new();
        for mut doc in cards.into_iter().filter(crate::resolver::cards::social) {
            doc.name = Some("A post".into());
            doc.status = Status::Missing;
            let gone = gone_card(&doc);
            assert_eq!(
                (gone.type_name.as_str(), gone.name.as_deref()),
                (GONE_POST_TYPE, None),
                "{}",
                doc.url
            );
            assert!(
                gone_social(&gone),
                "{} {} once gone",
                doc.source,
                doc.type_name
            );
            social.push(doc.type_name);
        }
        assert!(social.iter().any(|t| t == "VideoObject"), "{social:?}");
    }
    #[test]
    fn normalized_diff_classes_and_fetch_noise() {
        let mut before = ResourceMeta::new("https://example.org", "web", 10);
        before.name = Some("One".into());
        let mut after = before.clone();
        after.fetched_at += 1;
        after.ttl_secs = 99;
        after
            .attributes
            .insert("content_length".into(), "999".into());
        assert!(diff(Some(&normalize(&before)), Some(&normalize(&after))).is_none());
        // A post's counts are what it had when read: new counts are no change of the card, a new
        // text is.
        let post = |likes: u64, text: &str| crate::post::Post {
            network: "x".into(),
            url: "https://x.com/jack/status/20".into(),
            text: text.into(),
            counts: crate::post::Counts::now(Some(likes), None, None),
            quoted: Some(Box::new(crate::post::Post {
                text: format!("quoted {likes}"),
                ..Default::default()
            })),
            ..Default::default()
        };
        let (mut read, mut again) = (before.clone(), before.clone());
        read.post = Some(post(1, "a"));
        again.post = Some(post(2, "a"));
        assert!(diff(Some(&normalize(&read)), Some(&normalize(&again))).is_none());
        again.post = Some(post(2, "b"));
        assert_eq!(
            diff(Some(&normalize(&read)), Some(&normalize(&again)))
                .unwrap()
                .fields,
            ["post"]
        );
        // What the history keeps holds no quoted post.
        assert!(normalize(&again)["post"].get("quoted").is_none());
        let base = normalize(&before);
        for (field, value, class) in [
            ("name", json!("Two"), "renamed"),
            ("start", json!("2026-10-15T12:00:00Z"), "rescheduled"),
            ("end", json!("2026-10-15T13:00:00Z"), "rescheduled"),
            ("location", json!({"lat":1,"lon":2}), "relocated"),
            ("status", json!("missing"), "cancelled"),
            ("description", json!("Details"), "details"),
        ] {
            let mut after = base.clone();
            after[field] = value;
            assert_eq!(diff(Some(&base), Some(&after)).unwrap().class, class);
        }
        assert_eq!(diff(None, Some(&base)).unwrap().class, "created");
        assert_eq!(diff(Some(&base), None).unwrap().class, "deleted");
        let mut missing = base.clone();
        missing["status"] = json!("missing");
        assert_eq!(
            diff(Some(&missing), Some(&base)).unwrap().class,
            "uncancelled"
        );
    }
    /// A change line names its occurrence by the UID as it is stored, whichever writer passes
    /// the key: a UID that holds a link carrying a credential is written by its stand-in, a
    /// plain one as it is.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_change_line_names_its_occurrence_by_the_stored_uid(pool: PgPool) {
        let uri = "https://example.org/feed.ics";
        let id = crate::store::ensure_resource(&pool, uri).await.unwrap();
        let secret = "https://cal.example/event?token=SECRET";
        for uid in [secret, "plain-uid"] {
            let key = serde_json::to_string(&(uid, "")).unwrap();
            let mut tx = pool.begin().await.unwrap();
            append(
                &mut tx,
                &id,
                "ics",
                None,
                None,
                Diff {
                    class: "created",
                    fields: vec![],
                },
                Some(&key),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
        }
        let keys: Vec<String> = sqlx::query_scalar(
            "SELECT occurrence_key FROM resource_change WHERE resource_id=$1 ORDER BY seq",
        )
        .bind(&id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            keys,
            [
                stored_key(&serde_json::to_string(&(secret, "")).unwrap()),
                serde_json::to_string(&("plain-uid", "")).unwrap()
            ]
        );
        assert!(keys[0].starts_with("[\"uid:"), "{keys:?}");
        assert!(!keys.concat().contains("SECRET"), "{keys:?}");
        assert_eq!(stored_key("not a key"), "not a key");
    }

    /// The orphan re-check a cleanup batch runs under the write order reads only what its
    /// candidates need, never a table whole: their derivations by index (as children, and as
    /// children through an alias of theirs), their references and documents by resource. 100
    /// candidates among about 33,000 resources, 30,000 live derivations, 3,000 aliases and 60,000
    /// references read at most 400 rows of each, with the plan for the batch's values and the
    /// generic plan a prepared statement may switch to. Both statements of a batch find the same
    /// orphans: a lapsed derivation or none holds nothing, a live one holds its child and its
    /// alias's root, a reference holds what it names.
    #[sqlx::test(migrations = "../../migrations")]
    async fn the_orphan_recheck_reads_only_its_candidates_rows(pool: PgPool) {
        let mut conn = pool.acquire().await.unwrap();
        for statement in [
            "SET session_replication_role = replica",
            // 3,000 feeds that derive 30,000 events, all live, each event tagged twice; 3,000
            // of the events aliases of others.
            "INSERT INTO resource(id,uri) SELECT md5(p||n),'https://example.org/'||p||n FROM generate_series(1,30000) n,unnest(ARRAY['f','c']) p WHERE p='c' OR n<=3000",
            "INSERT INTO resource_derivation(parent_id,child_id,adapter) SELECT md5('f'||(1+n%3000)),md5('c'||n),'meetup' FROM generate_series(1,30000) n",
            "INSERT INTO resource_alias(alias_id,root_id,basis) SELECT md5('c'||n),md5('c'||(n+15000)),'canonical' FROM generate_series(1,3000) n",
            "INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT md5('c'||n),lpad((n%500)::text,52,'a'),'tag','/pub/test/tags/'||n||'/'||k,'event',now()-k*interval '1 day' FROM generate_series(1,30000) n,generate_series(1,2) k",
            // 100 resources orphaned 30 days ago and their 25 aliases: by n%5, the child of a
            // live derivation, the root of an alias that is one, the child of a lapsed one, free,
            // referenced.
            "INSERT INTO resource(id,uri,created_at,orphaned_at) SELECT md5('o'||n),'https://example.org/o'||n,now()-interval '40 days',now()-interval '30 days' FROM generate_series(1,100) n",
            "INSERT INTO resource(id,uri) SELECT md5('oa'||n),'https://example.org/oa'||n FROM generate_series(1,100) n WHERE n%5=1",
            "INSERT INTO resource_alias(alias_id,root_id,basis) SELECT md5('oa'||n),md5('o'||n),'canonical' FROM generate_series(1,100) n WHERE n%5=1",
            "INSERT INTO resource_derivation(parent_id,child_id,adapter,expires_at) SELECT md5('f'||n),CASE n%5 WHEN 1 THEN md5('oa'||n) ELSE md5('o'||n) END,'meetup',CASE WHEN n%5=2 THEN now()-interval '30 days' END FROM generate_series(1,100) n WHERE n%5 IN (0,1,2)",
            "INSERT INTO reference(resource_id,author,kind,object_path,created_at) SELECT md5('o'||n),lpad(n::text,52,'b'),'embed','/pub/test/embeds/'||n,now() FROM generate_series(1,100) n WHERE n%5=4",
            "RESET session_replication_role",
            "ANALYZE",
        ] {
            sqlx::raw_sql(statement).execute(&mut *conn).await.unwrap();
        }
        let orphans: Vec<String> = sqlx::query_scalar(
            "SELECT md5('o'||n) FROM generate_series(1,100) n WHERE n%5 IN (2,3) ORDER BY 1",
        )
        .fetch_all(&mut *conn)
        .await
        .unwrap();
        let ids: Vec<String> =
            sqlx::query_scalar("SELECT md5('o'||n) FROM generate_series(1,100) n")
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        let search = format!("SELECT r.id FROM resource r WHERE {ORPHAN} ORDER BY r.id LIMIT $2");
        let found: Vec<String> = sqlx::query_scalar(&search)
            .bind(7.0f64)
            .bind(1000i64)
            .bind(24.0f64)
            .fetch_all(&mut *conn)
            .await
            .unwrap();
        assert_eq!(found, orphans, "the candidate search");
        sqlx::raw_sql(&format!(
            "PREPARE recheck(float8,text[],float8) AS {}",
            recheck_statement()
        ))
        .execute(&mut *conn)
        .await
        .unwrap();
        let batch = format!("'{{{}}}'", ids.join(","));
        let mut tx = sqlx::Connection::begin(&mut *conn).await.unwrap();
        let rows: Vec<String> = sqlx::query(&format!("EXECUTE recheck(7,{batch},24)"))
            .fetch_all(&mut *tx)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get("id"))
            .collect();
        tx.rollback().await.unwrap();
        assert_eq!(rows, orphans, "the re-check");
        for mode in ["force_custom_plan", "force_generic_plan"] {
            let mut tx = sqlx::Connection::begin(&mut *conn).await.unwrap();
            sqlx::raw_sql(&format!("SET LOCAL plan_cache_mode = {mode}"))
                .execute(&mut *tx)
                .await
                .unwrap();
            let plan: Value = sqlx::query_scalar(&format!(
                "EXPLAIN (ANALYZE, FORMAT JSON) EXECUTE recheck(7,{batch},24)"
            ))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            tx.rollback().await.unwrap();
            // The rows the plan reads of each table (kept or filtered out, in every loop), and
            // whether it scans one whole.
            fn walk(
                node: &Value,
                read: &mut std::collections::HashMap<String, f64>,
                seq: &mut Vec<String>,
            ) {
                let n = |k: &str| node[k].as_f64().unwrap_or(0.0);
                if let Some(table) = node["Relation Name"].as_str() {
                    *read.entry(table.to_owned()).or_default() +=
                        (n("Actual Rows") + n("Rows Removed by Filter")) * n("Actual Loops");
                    if node["Node Type"] == "Seq Scan" {
                        seq.push(table.to_owned());
                    }
                }
                for child in node["Plans"].as_array().into_iter().flatten() {
                    walk(child, read, seq);
                }
            }
            let (mut read, mut seq) = (Default::default(), vec![]);
            walk(&plan[0]["Plan"], &mut read, &mut seq);
            let rows = |table: &str| read.get(table).copied().unwrap_or(0.0);
            // The tables the seed fills (the empty ones, scanned at no cost, aside).
            let filled = [
                "resource_derivation",
                "reference",
                "resource_alias",
                "resource",
            ];
            assert!(
                !seq.iter().any(|table| filled.contains(&table.as_str()))
                    && filled.iter().all(|table| rows(table) <= 400.0),
                "{mode}: scans {seq:?}, rows read {read:?}\n{plan}"
            );
        }
    }
}
