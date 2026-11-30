use super::{Container, EventStatus};
use crate::{changes, model::ResourceMeta};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::collections::{BTreeMap, BTreeSet};

pub struct Prepared {
    pub(crate) source: String,
    validators: Option<Value>,
    last: Option<i64>,
    fetched_at: i64,
    horizon: chrono::DateTime<chrono::Utc>,
    horizon_end: chrono::DateTime<chrono::Utc>,
    link_caps: (usize, usize),
    held: Option<Vec<String>>,
    missing: BTreeMap<String, u32>,
    holds: u32,
    rows: Vec<Value>,
    purge: Vec<Value>,
    changes: Vec<PendingChange>,
    change_count: usize,
    change_limit: usize,
    pub retry_secs: u64,
    pub dead_letter: bool,
    pub applied: bool,
    retention_days: u32,
    cursor: Option<super::adapters::cursor::Checkpoint>,
    /// Feed warnings found while building rows, added to the stored document.
    pub(crate) warnings: Vec<String>,
    delta: bool,
}
pub struct PendingChange {
    before: Option<Value>,
    after: Option<Value>,
    diff: changes::Diff,
    key: Option<String>,
}
fn patch(value: Option<&Value>, fields: &[String]) -> Option<Value> {
    value.map(|v| {
        let mut m = serde_json::Map::new();
        for k in fields.iter().map(String::as_str).chain(["type_path"]) {
            if let Some(x) = v.get(k) {
                m.insert(k.into(), x.clone());
            }
        }
        Value::Object(m)
    })
}
fn pending(before: Option<&Value>, after: &Value, key: String) -> Option<PendingChange> {
    let diff = changes::diff(before, Some(after))?;
    Some(PendingChange {
        before: patch(before, &diff.fields),
        after: patch(Some(after), &diff.fields),
        diff,
        key: Some(key),
    })
}
/// Carry a stable accepted venue over a failed enrichment, without overriding new page coordinates.
pub fn preserve_venue(doc: &mut ResourceMeta, old: &ResourceMeta) {
    if doc.event.attendance == Some(super::Attendance::Online) || doc.location.is_some() {
        return;
    }
    if let (Some(new), Some(previous)) = (&mut doc.event.venue, &old.event.venue) {
        if new.text == previous.text
            && new.address == previous.address
            && new.location.is_none()
            && new.osm_version.is_none()
            && previous.osm_version.is_some()
        {
            *new = previous.clone();
            if doc.event.tz.is_none() {
                doc.event.tz = old.event.tz.clone();
                doc.event.timezone_attribution = old.event.timezone_attribution.clone();
                super::page::finalize(doc, false);
            }
        }
    }
}
/// An occurrence's own page, when its URL names another resource than the feed.
fn page_url(doc: &ResourceMeta, id: &str, canonical_id: &str) -> Option<String> {
    crate::model::identity(&doc.url)
        .ok()
        .filter(|(target, _, _)| target != id && target != canonical_id)
        .map(|(_, url, _)| url)
}
/// What two keys of one feed share when they are one date: the document without its own page
/// link and status, and its start and name. A publisher that renumbers a date gives it a new UID
/// and a new page (Meetup: `/events/<token>/` -> `/events/<number>/`), so the feed's content
/// hash, which keeps the page link, differs. What a stored row gained after its feed gave it
/// (a resolved venue and zone, `preserve_venue`, or a looked-up point) is left out too: the
/// venue's own text, name and address count, and a point the feed or page gave. The description
/// counts by its words, so a stored copy still in Markdown matches one read since as plain text
/// (`markdown_plain`, Meetup).
type SameDate = (
    String,
    Option<chrono::DateTime<chrono::Utc>>,
    Option<String>,
);
fn same_date(doc: &ResourceMeta) -> SameDate {
    let mut value = changes::normalize(doc);
    if let Some(object) = value.as_object_mut() {
        let looked_up = matches!(
            object.get("location_source").and_then(Value::as_str),
            Some("osm" | "geocoded")
        );
        for field in ["url", "event_status", "tz", "timezone_attribution"] {
            object.remove(field);
        }
        if looked_up {
            object.remove("location");
            object.remove("location_source");
        }
        if let Some(venue) = object.get_mut("venue").and_then(Value::as_object_mut) {
            venue.retain(|k, _| matches!(k.as_str(), "text" | "name" | "address"));
        }
        if let Some(Value::String(text)) = object.get("description") {
            // Its words without marks: the same for Markdown and for text already read as
            // plain text, however often. No words is no description (`meetup_plain` keeps none).
            let words = crate::sources::markdown_plain(text)
                .split(|c: char| c.is_whitespace() || "*_`#>\\".contains(c))
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if words.is_empty() {
                object.remove("description");
            } else {
                object.insert("description".into(), Value::String(words));
            }
        }
    }
    (
        blake3::hash(value.to_string().as_bytes())
            .to_hex()
            .to_string(),
        doc.start,
        doc.name.clone(),
    )
}
/// How long after a snapshot's fetch its new keys are surely written: a key first listed later
/// was not listed in that snapshot (feeds are not read again this soon).
const LISTING_GAP_MS: i64 = 10 * 60 * 1000;
/// The first key of `keys` under `at` that no other row superseded yet.
fn take<K: Ord>(
    keys: &mut BTreeMap<K, Vec<String>>,
    at: &K,
    taken: &BTreeSet<String>,
) -> Option<String> {
    let list = keys.get_mut(at)?;
    while let Some(key) = list.pop() {
        if !taken.contains(&key) {
            return Some(key);
        }
    }
    None
}
/// Read, bound, hash and diff outside the global write/sequence locks. Apply rechecks the snapshot fence.
pub async fn prepare(
    pool: &PgPool,
    id: &str,
    container: &Container,
    fetched_at: i64,
    normal_ttl: u64,
) -> Result<Prepared> {
    // Every source's UIDs as they are stored (`super::stored_uid`), whichever parser or adapter
    // gave them.
    let stored;
    let container = if container
        .occurrences
        .iter()
        .map(|o| &o.uid)
        .chain(&container.deleted_uids)
        .any(|uid| crate::capability::contains_credential(uid))
    {
        let mut c = container.clone();
        for o in &mut c.occurrences {
            o.uid = super::stored_uid(std::mem::take(&mut o.uid));
        }
        c.deleted_uids = c.deleted_uids.into_iter().map(super::stored_uid).collect();
        stored = c;
        &stored
    } else {
        container
    };
    let state=sqlx::query("SELECT (extract(epoch FROM last_snapshot_at)*1000)::bigint AS last_snapshot_at,held_keys,missing_keys,hold_count FROM event_fetch WHERE resource_id=$1").bind(id).fetch_optional(pool).await?;
    let last = state
        .as_ref()
        .and_then(|r| r.get::<Option<i64>, _>("last_snapshot_at"));
    let held: Option<Vec<String>> = state.as_ref().and_then(|r| r.get("held_keys"));
    let mut missing: BTreeMap<String, u32> = state
        .as_ref()
        .map(|r| serde_json::from_value(r.get("missing_keys")))
        .transpose()?
        .unwrap_or_default();
    let old_holds = state
        .as_ref()
        .map_or(0, |r| r.get::<i32, _>("hold_count") as u32);
    let source_uri: String = sqlx::query_scalar("SELECT uri FROM resource WHERE id=$1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    let canonical_id = crate::model::identity(&super::calendar::canonical_feed(&source_uri))?.0;
    let rows=sqlx::query("SELECT uid,recurrence_id,doc,status,content_hash,sequence,modified_at FROM occurrence WHERE resource_id=$1 ORDER BY uid,recurrence_id").bind(id).fetch_all(pool).await?;
    let now = chrono::Utc::now();
    let mutable = |d: &ResourceMeta| {
        d.start
            .is_some_and(|at| at >= container.horizon_start && at <= container.horizon_end)
            && d.end.or(d.start).is_none_or(|end| {
                end.checked_add_signed(chrono::Duration::hours(24))
                    .is_none_or(|at| now < at)
            })
    };
    let mut old = BTreeMap::new();
    let mut purge = vec![];
    for row in rows {
        let uid: String = row.get("uid");
        let rid: String = row.get("recurrence_id");
        let doc: ResourceMeta = serde_json::from_value(row.get("doc"))?;
        let status: String = row.get("status");
        if (matches!(status.as_str(), "cancelled" | "superseded")
            || doc.start.is_some_and(|at| at < container.horizon_start))
            && doc.end.or(doc.start).is_some_and(|at| {
                at.checked_add_signed(chrono::Duration::days(i64::from(
                    container.limits.retention_days,
                )))
                .is_some_and(|at| at < now)
            })
        {
            purge.push(json!({"uid":uid,"rid":rid}));
            continue;
        }
        old.insert(
            serde_json::to_string(&(&uid, &rid))?,
            (
                uid,
                rid,
                doc,
                status,
                row.get::<String, _>("content_hash"),
                row.get::<i64, _>("sequence"),
                row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("modified_at"),
            ),
        );
    }
    let keys: BTreeSet<_> = old
        .iter()
        .filter(|(_, (_, _, d, s, _, _, _))| {
            mutable(d) && !matches!(s.as_str(), "cancelled" | "superseded")
        })
        .map(|(k, _)| k.clone())
        .collect();
    let mut incoming: BTreeSet<_> = container
        .occurrences
        .iter()
        .filter(|o| {
            (mutable(&o.doc) || !old.contains_key(&o.key()))
                && (old.contains_key(&o.key())
                    || o.doc.start.is_some_and(|at| {
                        at >= container.horizon_start && at <= container.horizon_end
                    }))
        })
        .map(|o| o.key())
        .collect();
    let fetched_keys = incoming.clone();
    let deleted: BTreeSet<_> = container.deleted_uids.iter().collect();
    if container.delta {
        incoming.extend(keys.iter().cloned());
    }
    incoming.retain(|key| {
        !old.get(key)
            .is_some_and(|(uid, _, _, _, _, _, _)| deleted.contains(uid))
    });
    ensure!(
        container.occurrences.len() <= container.limits.max_rows,
        "incoming occurrence cap"
    );
    let fresh: Vec<_> = incoming.difference(&keys).cloned().collect();
    let losses: Vec<_> = keys.difference(&incoming).cloned().collect();
    let repeated = held
        .as_ref()
        .is_some_and(|h| h.iter().cloned().collect::<BTreeSet<_>>() == incoming);
    let row_growth = incoming.iter().filter(|k| !old.contains_key(*k)).count();
    let excessive = old.len() + row_growth > container.limits.max_rows
        || (!repeated && !old.is_empty() && fresh.len() > container.limits.max_new_keys);
    let hold = excessive || (losses.len() * 2 > keys.len() && !repeated);
    let holds = if hold { old_holds.saturating_add(1) } else { 0 };
    let floor = normal_ttl
        .max(container.limits.cadence_floor)
        .max(container.held_retry_secs)
        .max(3600);
    // A first hold is confirmed soon (`held_retry_secs`, never sooner than the feed's cadence
    // floor): an identical snapshot then releases it before the feed changes again. Later holds
    // back off from the normal cadence, and so does a snapshot no newer than the stored one.
    let retry = if holds == 1 {
        container
            .held_retry_secs
            .max(container.limits.cadence_floor)
            .max(1)
    } else {
        floor
            .saturating_mul(
                1u64.checked_shl(holds.saturating_sub(1))
                    .unwrap_or(u64::MAX),
            )
            .min(7 * 86400)
            .max(floor)
    };
    let mut plan = Prepared {
        source: container
            .cursor
            .as_ref()
            .map_or_else(|| "event".to_owned(), |c| c.adapter.clone()),
        validators: container
            .validators
            .as_ref()
            .map(|validators| {
                let mut validators = validators.clone();
                // A `Link` header that names a link carrying a credential is not kept.
                if validators.link.as_deref().is_some_and(|link| {
                    crate::capability::link_header_names_capability(link, &source_uri)
                }) {
                    validators.link = None;
                }
                serde_json::to_value(validators)
            })
            .transpose()?,
        retention_days: container.limits.retention_days,
        cursor: container.cursor.clone(),
        warnings: vec![],
        delta: container.delta,
        last,
        fetched_at,
        horizon: container.horizon_start,
        horizon_end: container.horizon_end,
        link_caps: container.link_caps,
        held: None,
        missing: BTreeMap::new(),
        holds,
        rows: vec![],
        purge,
        changes: vec![],
        change_count: 0,
        change_limit: container.limits.max_changes,
        retry_secs: retry,
        dead_letter: holds >= container.limits.max_holds,
        applied: !hold && last.is_none_or(|at| fetched_at > at),
    };
    if !plan.applied {
        plan.held = if hold {
            Some(incoming.into_iter().collect())
        } else {
            held
        };
        plan.missing = missing;
        return Ok(plan);
    }
    missing.retain(|k, _| keys.contains(k) && !incoming.contains(k));
    let mut cancelled: BTreeSet<_> = old
        .iter()
        .filter(|(key, (uid, _, doc, _, _, _, _))| {
            deleted.contains(uid) && mutable(doc) && !fetched_keys.contains(*key)
        })
        .map(|(k, _)| k.clone())
        .collect();
    for k in losses.into_iter().filter(|_| !container.delta) {
        let count = missing.entry(k.clone()).or_default();
        *count += if repeated { 2 } else { 1 };
        if *count >= 2 {
            cancelled.insert(k);
        }
    }
    let mut applied = incoming.clone();
    for k in missing.keys() {
        if !cancelled.contains(k) {
            applied.insert(k.clone());
        }
    }
    missing.retain(|k, _| !cancelled.contains(k));
    plan.missing = missing;
    let mut hashes: BTreeMap<_, Vec<String>> = BTreeMap::new();
    let mut dates: BTreeMap<SameDate, Vec<String>> = BTreeMap::new();
    for (key, (uid, _, d, status, hash, _, _)) in &old {
        if !incoming.contains(key) && status != "superseded" && mutable(d) {
            hashes
                .entry((hash.clone(), d.start, d.name.clone()))
                .or_default()
                .push(key.clone());
            // By its date only a key that left a whole feed (a delta feed lists only what
            // changed) while it was live: not one its publisher cancelled or deleted.
            if !container.delta && status != "cancelled" && !deleted.contains(uid) {
                dates.entry(same_date(d)).or_default().push(key.clone());
            }
        }
    }
    // The dates the feed lists now, by the keys listing them: each accepted row as written
    // (below), and its stored document while the date is the same, as the feed may have
    // changed its text since a dropped key was stored.
    let mut live: BTreeMap<SameDate, BTreeSet<String>> = BTreeMap::new();
    // Only when a key may be dropped now: one cancelled now, or one cancelled earlier and gone.
    let dropping = !container.delta
        && (!cancelled.is_empty()
            || old.iter().any(|(key, (_, _, d, status, _, _, _))| {
                status == "cancelled" && !fetched_keys.contains(key) && mutable(d)
            }));
    if dropping {
        for item in &container.occurrences {
            let key = item.key();
            if !fetched_keys.contains(&key) || !incoming.contains(&key) {
                continue;
            }
            if let Some((_, _, d, status, _, _, _)) = old.get(&key) {
                if d.start == item.doc.start
                    && !matches!(status.as_str(), "cancelled" | "superseded")
                {
                    live.entry(same_date(d)).or_default().insert(key);
                }
            }
        }
    }
    let mut superseded = BTreeSet::new();
    for item in &container.occurrences {
        let key = item.key();
        let previous = old.get(&key);
        if previous.is_none()
            && item
                .doc
                .start
                .is_some_and(|at| at < container.horizon_start || at > container.horizon_end)
        {
            continue;
        }
        if previous.is_some_and(|(_, _, d, _, _, seq, modified)| {
            (!container.delta && !mutable(d))
                || *seq > item.sequence
                || *seq == item.sequence && modified.zip(item.modified).is_some_and(|(a, b)| a > b)
        }) {
            continue;
        }
        let mut doc = item.doc.clone();
        let mut modified = item.modified;
        if let Some((_, _, old, _, _, _, _)) = previous {
            preserve_venue(&mut doc, old);
        }
        // The last step before `apply` casts these instants from text: `preserve_venue` may have
        // re-derived the times under the stored zone, so bound them again whatever ran before
        // (`bound_instants` is the early pass). An out-of-range start keeps the stored row (in a
        // non-delta feed it is then cancelled after two snapshots), with the feed's warning.
        if !super::bound_item(&mut doc, &mut modified) {
            if !plan
                .warnings
                .iter()
                .any(|w| w == "occurrence_start_out_of_range")
            {
                plan.warnings.push("occurrence_start_out_of_range".into());
            }
            continue;
        }
        // The last step before the row is written: nothing in it names a credential but the
        // feed's own link (`capability::strip_document`), whatever put it in.
        crate::capability::strip_document(&mut doc, &source_uri)?;
        let mut after = changes::normalize(&doc);
        let before = previous.map(|(_, _, d, _, _, _, _)| changes::normalize(d));
        let supersedes = if previous.is_none() {
            take(
                &mut hashes,
                &(item.content_hash.clone(), doc.start, doc.name.clone()),
                &superseded,
            )
            .or_else(|| take(&mut dates, &same_date(&doc), &superseded))
        } else {
            None
        };
        if dropping && incoming.contains(&key) {
            live.entry(same_date(&doc)).or_default().insert(key.clone());
        }
        if let Some(key) = &supersedes {
            superseded.insert(key.clone());
            cancelled.remove(key);
            after["supersedes"] = json!(key);
        }
        if let Some(change) = pending(before.as_ref(), &after, key.clone()) {
            plan.push_change(change, container.limits.max_changes);
        }
        let url = page_url(&doc, id, &canonical_id);
        plan.rows.push(json!({"uid":item.uid,"rid":item.recurrence_id,"start":doc.start,"end":doc.end,"name":doc.name,"venue_id":doc.event.venue.as_ref().and_then(|v|v.resource_id.as_deref()),"status":doc.event.event_status.as_ref().unwrap_or(&EventStatus::Scheduled).as_str(),"url":url,"doc":doc,"lat":doc.location.as_ref().map(|p|p.lat),"lon":doc.location.as_ref().map(|p|p.lon),"sequence":item.sequence,"modified":modified,"hash":item.content_hash}));
    }
    // A key the feed dropped, cancelled now or by an earlier snapshot, is superseded instead when
    // another key lists its date and was first listed once it was gone: the date was renumbered
    // (the new key's first copy differed, or a release before this rule missed the link change).
    // Cancelled now (missing twice): the other key is first listed at or after the previous
    // snapshot, the first one without this key. Cancelled earlier: more than `LISTING_GAP_MS`
    // after this key's stored document was fetched (its last listing, whose own new keys are
    // written within seconds of that fetch); not for NIP-52 members, whose stored document is
    // the member's own fetch; and only when it was cancelled for leaving the feed (its last
    // `cancelled` change after that time), not by its publisher. A key listed beside it before
    // is a second session of that date, and the dropped one stays cancelled. First listed = the key's `created` change; without
    // one, or once the key superseded another, nothing is superseded.
    if dropping && !live.is_empty() {
        let mut dropped: Vec<_> = old
            .iter()
            .filter(|(key, (uid, _, d, status, _, _, _))| {
                !superseded.contains(*key)
                    && !deleted.contains(uid)
                    && (cancelled.contains(*key) && status != "cancelled"
                        || status == "cancelled" && !fetched_keys.contains(*key) && mutable(d))
            })
            .filter_map(|(key, (_, _, d, status, _, _, _))| {
                let earlier = status == "cancelled";
                let since = if !earlier {
                    plan.last.map(|at| at - 1)
                } else if d.source != "nip52" {
                    Some(d.fetched_at.saturating_add(LISTING_GAP_MS))
                } else {
                    None
                }?;
                live.get_key_value(&same_date(d))
                    .map(|(date, twins)| (key, since, earlier, date, twins))
            })
            .collect();
        let earlier: Vec<String> = dropped
            .iter()
            .filter(|(_, _, earlier, _, _)| *earlier)
            .map(|(key, _, _, _, _)| (*key).clone())
            .collect();
        if !earlier.is_empty() {
            // A publisher's own cancellation is written with the fetch that listed it, so its
            // change is not later than `since`.
            let gone: BTreeMap<String, i64> = sqlx::query_as(
                "SELECT occurrence_key,(extract(epoch FROM max(changed_at))*1000)::bigint FROM resource_change WHERE resource_id=$1 AND class='cancelled' AND occurrence_key=ANY($2) GROUP BY occurrence_key",
            )
            .bind(id)
            .bind(&earlier)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
            dropped.retain(|(key, since, earlier, _, _)| {
                !*earlier || gone.get(key.as_str()).is_some_and(|at| at > since)
            });
        }
        // The latest `since` first: a twin listed after it also fits every key with an earlier one.
        dropped.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        if !dropped.is_empty() {
            // Each date's twins once, however many dropped keys share that date.
            let dates: BTreeMap<&SameDate, &BTreeSet<String>> = dropped
                .iter()
                .map(|(_, _, _, date, twins)| (*date, *twins))
                .collect();
            let twins: Vec<String> = dates
                .values()
                .flat_map(|twins| twins.iter())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .cloned()
                .collect();
            let listed: BTreeMap<String, i64> = sqlx::query_as(
                "SELECT occurrence_key,(extract(epoch FROM min(changed_at) FILTER (WHERE class='created'))*1000)::bigint FROM resource_change WHERE resource_id=$1 AND occurrence_key=ANY($2) GROUP BY occurrence_key HAVING count(*) FILTER (WHERE class='created')>0 AND NOT bool_or(coalesce(after ? 'supersedes',false))",
            )
            .bind(id)
            .bind(&twins)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
            // Per date, its listed twins by first listing; a dropped key takes the first one listed
            // after `since`, and each twin is taken once (a key can stand under two dates).
            let mut free: BTreeMap<&SameDate, BTreeSet<(i64, &String)>> = dates
                .into_iter()
                .map(|(date, twins)| {
                    let firsts = twins
                        .iter()
                        .filter_map(|twin| listed.get(twin).map(|at| (*at, twin)))
                        .collect();
                    (date, firsts)
                })
                .collect();
            let lowest = String::new();
            let mut used: BTreeSet<&String> = BTreeSet::new();
            for (key, since, _, date, _) in dropped {
                let Some(firsts) = free.get_mut(date) else {
                    continue;
                };
                let twin = loop {
                    let Some(&(at, twin)) =
                        firsts.range((since.saturating_add(1), &lowest)..).next()
                    else {
                        break None;
                    };
                    firsts.remove(&(at, twin));
                    if at > since && used.insert(twin) {
                        break Some(twin);
                    }
                };
                if let Some(twin) = twin {
                    superseded.insert(key.clone());
                    cancelled.remove(key);
                    // The twin's change line names the key it supersedes, as a new key's does.
                    if let Some((_, _, d, _, _, _, _)) = old.get(twin) {
                        let before = changes::normalize(d);
                        let mut after = before.clone();
                        after["supersedes"] = json!(key);
                        if let Some(change) = pending(Some(&before), &after, twin.clone()) {
                            plan.push_change(change, container.limits.max_changes);
                        }
                    }
                }
            }
        }
    }
    for key in cancelled.iter().chain(superseded.iter()) {
        let Some((uid, rid, old, _, hash, seq, modified)) = old.get(key) else {
            continue;
        };
        if !mutable(old) {
            continue;
        }
        let mut doc = old.clone();
        crate::capability::strip_document(&mut doc, &source_uri)?;
        let status = if superseded.contains(key) {
            "superseded"
        } else {
            doc.event.event_status = Some(EventStatus::Cancelled);
            "cancelled"
        };
        if status == "cancelled" {
            if let Some(c) = pending(
                Some(&changes::normalize(old)),
                &changes::normalize(&doc),
                key.clone(),
            ) {
                plan.push_change(c, container.limits.max_changes);
            }
        }
        plan.missing.remove(key);
        let url = page_url(&doc, id, &canonical_id);
        plan.rows.push(json!({"uid":uid,"rid":rid,"start":doc.start,"end":doc.end,"name":doc.name,"venue_id":doc.event.venue.as_ref().and_then(|v|v.resource_id.as_deref()),"status":status,"url":url,"doc":doc,"lat":doc.location.as_ref().map(|p|p.lat),"lon":doc.location.as_ref().map(|p|p.lon),"sequence":seq,"modified":modified,"hash":hash}));
    }
    Ok(plan)
}
pub async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    plan: &Prepared,
) -> Result<Option<bool>> {
    sqlx::query("INSERT INTO event_fetch(resource_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    let current: Option<i64> = sqlx::query_scalar(
        "SELECT (extract(epoch FROM last_snapshot_at)*1000)::bigint FROM event_fetch WHERE resource_id=$1 FOR UPDATE",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    if current != plan.last || current.is_some_and(|at| plan.fetched_at <= at) {
        return Ok(None);
    }
    if let Some(cursor) = &plan.cursor {
        if !cursor.check(tx, id).await? {
            return Ok(None);
        }
    }
    sqlx::query("UPDATE event_fetch SET last_snapshot_at=to_timestamp($2::float8/1000),held_keys=$3,missing_keys=$4,hold_count=$5,horizon_start=$6,retention_days=$7,validators=coalesce($8,validators),horizon_end=$9 WHERE resource_id=$1").bind(id).bind(plan.fetched_at).bind(&plan.held).bind(json!(plan.missing)).bind(plan.holds as i32).bind(plan.horizon).bind(plan.retention_days as i32).bind(&plan.validators).bind(plan.horizon_end).execute(&mut **tx).await?;

    if !plan.applied {
        sqlx::query("INSERT INTO source_state(source,feed_held_total) VALUES($1,1) ON CONFLICT(source) DO UPDATE SET feed_held_total=source_state.feed_held_total+1").bind(&plan.source).execute(&mut **tx).await?;
        return Ok(Some(false));
    }
    for chunk in plan.purge.chunks(256) {
        sqlx::query("DELETE FROM occurrence WHERE resource_id=$1 AND (uid,recurrence_id) IN(SELECT j->>'uid',j->>'rid' FROM unnest($2::jsonb[]) j)").bind(id).bind(chunk).execute(&mut **tx).await?;
    }
    // Bound the encoded jsonb[] buffer independently of the retained plan.
    for chunk in plan.rows.chunks(256) {
        sqlx::query("INSERT INTO occurrence(resource_id,uid,recurrence_id,start_at,end_at,name,venue_id,status,url,doc,point,sequence,modified_at,content_hash) SELECT $1,j->>'uid',j->>'rid',(j->>'start')::timestamptz,(j->>'end')::timestamptz,j->>'name',j->>'venue_id',j->>'status',j->>'url',j->'doc',CASE WHEN j->>'lat' IS NULL THEN NULL ELSE ST_SetSRID(ST_MakePoint((j->>'lon')::float8,(j->>'lat')::float8),4326) END,(j->>'sequence')::bigint,(j->>'modified')::timestamptz,j->>'hash' FROM unnest($2::jsonb[]) j ON CONFLICT(resource_id,uid,recurrence_id) DO UPDATE SET start_at=excluded.start_at,end_at=excluded.end_at,name=excluded.name,venue_id=excluded.venue_id,status=excluded.status,url=excluded.url,doc=excluded.doc,point=excluded.point,sequence=excluded.sequence,modified_at=excluded.modified_at,content_hash=excluded.content_hash").bind(id).bind(chunk).execute(&mut **tx).await?;
    }
    if let Some(cursor) = &plan.cursor {
        cursor.commit(tx, id).await?;
    }
    if plan.delta {
        // A delta feed may never resend a far event, so its links follow the horizon here.
        sqlx::query(crate::store::LOCK_PARENT_ADAPTER)
            .bind(id)
            .execute(&mut **tx)
            .await?;
        sqlx::query(crate::store::EXTEND_PARENT_DERIVATIONS)
            .bind(id)
            .bind(plan.horizon_end)
            .bind(plan.link_caps.0 as i64)
            .bind(plan.link_caps.1 as i64)
            .execute(&mut **tx)
            .await?;
    }
    Ok(Some(true))
}
impl Prepared {
    /// The venues this snapshot's occurrences name.
    pub(crate) fn venues(&self) -> impl Iterator<Item = &str> {
        self.rows.iter().filter_map(|row| row["venue_id"].as_str())
    }
    pub fn exceeds_limit(&self, additional: usize) -> bool {
        self.change_count.saturating_add(additional) > self.change_limit
    }
    pub async fn append_summary(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        id: &str,
        parent: Option<&changes::Diff>,
    ) -> Result<()> {
        changes::append(
            tx,
            id,
            &self.source,
            None,
            Some(json!({"occurrence_changes":self.change_count,"resource_changes":usize::from(parent.is_some()),"change_count":self.change_count+usize::from(parent.is_some()),"resource_change":parent.map(|d|json!({"class":d.class,"fields":d.fields})),"type_path":["Thing","Event"]})),
            changes::Diff {
                class: "details",
                fields: if parent.is_some() { vec!["occurrence_changes".into(), "resource_change".into()] } else { vec!["occurrence_changes".into()] },
            },
            None,
        )
        .await
    }
    fn push_change(&mut self, change: PendingChange, cap: usize) {
        self.change_count += 1;
        if self.changes.len() < cap {
            self.changes.push(change);
        }
    }
    pub async fn append_changes(&self, tx: &mut Transaction<'_, Postgres>, id: &str) -> Result<()> {
        for change in &self.changes {
            changes::append(
                tx,
                id,
                &self.source,
                change.before.clone(),
                change.after.clone(),
                changes::Diff {
                    class: change.diff.class,
                    fields: change.diff.fields.clone(),
                },
                change.key.as_deref(),
            )
            .await?;
        }
        Ok(())
    }
}
#[derive(serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct OccurrenceRef {
    pub uid: String,
    pub recurrence_id: Option<String>,
}

#[cfg(test)]
mod same_date_tests {
    use super::*;

    fn doc(description: Option<&str>) -> ResourceMeta {
        ResourceMeta {
            name: Some("Casual meetup".into()),
            description: description.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn description_counts_by_its_words_however_often_read_as_plain_text() {
        let raw = doc(Some("This event is \\*local\\* and **free**"));
        let mut plain = raw.description.clone();
        for _ in 0..3 {
            plain = plain.map(|t| crate::sources::markdown_plain(&t));
            assert_eq!(same_date(&raw), same_date(&doc(plain.as_deref())));
        }
        assert_eq!(
            same_date(&raw),
            same_date(&doc(Some("This event is local and free")))
        );
        assert_ne!(
            same_date(&raw),
            same_date(&doc(Some("This event is remote")))
        );
    }

    #[test]
    fn a_description_without_words_is_none() {
        assert_eq!(same_date(&doc(Some("**"))), same_date(&doc(None)));
        assert_eq!(same_date(&doc(Some(" \\* _ "))), same_date(&doc(None)));
    }
}
