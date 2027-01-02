//! Suppression: an operator takes one item down, and it stays down until lifted
//! (docs/operations.md, Take an item down).
//!
//! An order ([`suppress`]) names an item by its address, never by a row: the resource ID is the
//! hash of the normalized URI, so a row or a card that is deleted and made again is down again. It
//! holds every address that shows the item ([`addresses`]): its root link, its aliases, the
//! catalogue card it is built from and every link built from that card. Links are flagged
//! (`resource.suppressed`), which the search views leave out, and are not fetched; catalogue cards
//! are kept apart (`suppressed_card`), where the importers go on writing them. [`refuse`] answers
//! 451 for a read that names the item, and [`strip`] takes it out of other cards.
//!
//! Each [`Source`] has an order of its own: one neither changes nor lifts another's, and an item is
//! back once no source holds it.
use crate::api::{ApiError, Card, ResourceDetail};
use crate::model::{self, Credit, CreditField};
use crate::store::{lock_writers, WriteOrder};
use anyhow::Result;
use axum::http::StatusCode;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use utoipa::ToSchema;

/// Who gave an order. The admin listener gives the operator's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Operator,
    /// A moderation service's `remove`.
    Moderation,
    /// A resource Nexus took down.
    Nexus,
}
impl Source {
    pub const ALL: [Self; 3] = [Self::Operator, Self::Moderation, Self::Nexus];
    pub fn name(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Moderation => "moderation",
            Self::Nexus => "nexus",
        }
    }
}
/// Why an item is down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Against the law, where no other reason says it closer.
    Illegal,
    ChildSafety,
    Copyright,
    PersonalData,
    /// Harassment, threats or hate.
    Abuse,
    /// Malware or phishing.
    Malware,
    Spam,
    Other,
}
impl Reason {
    pub const ALL: [Self; 8] = [
        Self::Illegal,
        Self::ChildSafety,
        Self::Copyright,
        Self::PersonalData,
        Self::Abuse,
        Self::Malware,
        Self::Spam,
        Self::Other,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Illegal => "illegal",
            Self::ChildSafety => "child_safety",
            Self::Copyright => "copyright",
            Self::PersonalData => "personal_data",
            Self::Abuse => "abuse",
            Self::Malware => "malware",
            Self::Spam => "spam",
            Self::Other => "other",
        }
    }
}
/// One source's order on an item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Order {
    pub source: String,
    pub reason: String,
    pub suppressed_at: DateTime<Utc>,
}
/// An item and the orders on it, for the operator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    /// The resource ID of its root link.
    pub id: String,
    /// Whether any source holds it down.
    pub suppressed: bool,
    pub orders: Vec<Order>,
    /// Every address that is down with it.
    pub uris: Vec<String>,
}
/// A line of the operator's log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct LogLine {
    pub seq: i64,
    pub entry: String,
    pub action: String,
    pub item_id: String,
    pub source: String,
    pub reason: String,
    pub done_at: DateTime<Utc>,
}
/// A line of the public log: what was done and why, never to what.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct PublicLogLine {
    /// Names one order: the lines that change or lift it carry the same. Random, so it says
    /// nothing about the item.
    pub entry: String,
    /// `suppressed` or `lifted`. A second `suppressed` line of an entry gives its new reason.
    pub action: String,
    /// `operator`, `moderation` or `nexus`.
    pub source: String,
    /// `illegal`, `child_safety`, `copyright`, `personal_data`, `abuse`, `malware`, `spam` or
    /// `other`.
    pub reason: String,
    /// The day it was done (UTC).
    pub date: NaiveDate,
}
impl From<LogLine> for PublicLogLine {
    fn from(line: LogLine) -> Self {
        Self {
            entry: line.entry,
            action: line.action,
            source: line.source,
            reason: line.reason,
            date: line.done_at.date_naive(),
        }
    }
}
/// What an order names.
#[derive(Clone, Debug)]
pub enum Named {
    Uri(String),
    Id(String),
}
/// The writers an order waits for did not finish in time: nothing was changed.
#[derive(Debug)]
pub struct Busy;
impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the database is busy writing; retry shortly")
    }
}
impl std::error::Error for Busy {}
/// `error` as [`Busy`] when it is a lock wait that ran out (57014, 55P03) or a deadlock (40P01).
fn busy(error: anyhow::Error) -> anyhow::Error {
    let code = error
        .downcast_ref::<sqlx::Error>()
        .and_then(|e| e.as_database_error())
        .and_then(|e| e.code());
    match code.as_deref() {
        Some("57014" | "55P03" | "40P01") => anyhow::Error::new(Busy),
        _ => error,
    }
}

/// Every resource ID `named` may be known by: its own, and its root's by the static alias rule.
fn names(named: &Named) -> Result<Vec<String>> {
    Ok(match named {
        Named::Id(id) => vec![id.clone()],
        Named::Uri(uri) => {
            let mut ids = vec![model::identity(uri)?.0];
            if let Some(alias) = crate::alias::root(uri) {
                ids.push(model::identity(&alias.root)?.0);
            }
            ids
        }
    })
}
/// Whether one of `ids`, or the root one is an alias of, is down.
pub async fn down(pool: &PgPool, ids: &[String]) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM suppression_address WHERE address_id=ANY($1)) OR EXISTS(SELECT 1 FROM resource_alias a JOIN suppression_address s ON s.address_id=a.root_id WHERE a.alias_id=ANY($1))")
        .bind(ids)
        .fetch_one(pool)
        .await
}
/// The answer for an item that is down.
pub(crate) fn unavailable() -> ApiError {
    ApiError(
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
        "this item was taken down on this instance".into(),
    )
}
/// 451 when `id`, or the root it is an alias of, is down.
pub(crate) async fn refuse(pool: &PgPool, id: &str) -> Result<(), ApiError> {
    match down(pool, &[id.to_owned()]).await? {
        true => Err(unavailable()),
        false => Ok(()),
    }
}
/// [`refuse`] for a link in any spelling, one this instance never stored among them.
pub(crate) async fn refuse_uri(pool: &PgPool, uri: &str) -> Result<(), ApiError> {
    let ids = names(&Named::Uri(uri.into())).map_err(|e| ApiError::bad(e.to_string()))?;
    match down(pool, &ids).await? {
        true => Err(unavailable()),
        false => Ok(()),
    }
}
/// `ids` without those that are down, in their order: what a batch read answers for.
pub(crate) async fn shown(pool: &PgPool, ids: Vec<String>) -> Result<Vec<String>, sqlx::Error> {
    let hidden = hidden(pool, ids.iter().cloned()).await?;
    Ok(ids.into_iter().filter(|id| !hidden.contains(id)).collect())
}

/// The resource ID of a link as it is written, when it is one.
fn own_id(uri: &str) -> Option<String> {
    model::identity(uri).ok().map(|(id, _, _)| id)
}
/// The resource IDs a link another card names may have ([`names`]); none when it is no link.
fn link_ids(uri: &str) -> Vec<String> {
    names(&Named::Uri(uri.into())).unwrap_or_default()
}
/// Whether an entry with `id` or `uri` is one of `hidden`.
fn is_hidden(hidden: &HashSet<String>, id: Option<&str>, uri: Option<&str>) -> bool {
    id.is_some_and(|id| hidden.contains(id))
        || uri.is_some_and(|uri| link_ids(uri).iter().any(|id| hidden.contains(id)))
}
/// Every ID of an episode: its card's, its link's and its other links'.
fn episode_ids(e: &crate::episodes::Episode) -> Vec<String> {
    let links = std::iter::once(&e.uri).chain(&e.aliases);
    let ids = links.flat_map(|uri| link_ids(uri));
    e.id.iter().cloned().chain(ids).collect()
}
/// The fields of `credits` whose value came from an item that is down.
fn credited(hidden: &HashSet<String>, credits: &[Credit]) -> Vec<CreditField> {
    credits
        .iter()
        .filter(|c| is_hidden(hidden, None, Some(&c.source_url)))
        .map(|c| c.field)
        .collect()
}
/// Whether anything is down. On most instances nothing is, and a read then looks no further.
async fn any(pool: &PgPool) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM suppression_address)")
        .fetch_one(pool)
        .await
}
/// Which of the resource IDs `named` are down, or aliases of a root that is.
async fn hidden(
    pool: &PgPool,
    named: impl IntoIterator<Item = String>,
) -> Result<HashSet<String>, sqlx::Error> {
    let ids: BTreeSet<String> = named.into_iter().collect();
    if ids.is_empty() {
        return Ok(HashSet::new());
    }
    let ids: Vec<String> = ids.into_iter().collect();
    let found: Vec<String> =
        sqlx::query_scalar("SELECT address_id FROM suppression_address WHERE address_id=ANY($1) UNION SELECT a.alias_id FROM resource_alias a JOIN suppression_address s ON s.address_id=a.root_id WHERE a.alias_id=ANY($1) AND EXISTS(SELECT 1 FROM suppression)")
            .bind(ids)
            .fetch_all(pool)
            .await?;
    Ok(found.into_iter().collect())
}
/// Takes what is down out of `cards`: the entries that name other items (`also_on`, `maybe_same`,
/// `episodes`, a post's `quoted`), and with their credit the values taken from one. The last step
/// of every read, after the sources that add entries a card's own query cannot leave out.
pub(crate) async fn strip<'a>(
    pool: &PgPool,
    cards: impl IntoIterator<Item = &'a mut Card>,
) -> Result<(), ApiError> {
    let mut cards: Vec<&mut Card> = cards.into_iter().collect();
    if cards.is_empty() || !any(pool).await? {
        return Ok(());
    }
    let mut named = vec![];
    for card in &cards {
        for entry in &card.also_on {
            named.extend(entry.id.clone());
            named.extend(link_ids(&entry.uri));
        }
        for entry in card.maybe_same.iter().flatten() {
            named.push(entry.id.clone());
            named.extend(link_ids(&entry.uri));
        }
        named.extend(card.episodes.iter().flatten().flat_map(episode_ids));
        let quoted = card.post.iter().filter_map(|p| p.quoted.as_ref());
        named.extend(quoted.flat_map(|q| link_ids(&q.url)));
        named.extend(card.credits.iter().flat_map(|c| link_ids(&c.source_url)));
    }
    let hidden = hidden(pool, named).await?;
    if hidden.is_empty() {
        return Ok(());
    }
    for card in &mut cards {
        card.also_on
            .retain(|e| !is_hidden(&hidden, e.id.as_deref(), Some(&e.uri)));
        if let Some(maybe) = &mut card.maybe_same {
            maybe.retain(|e| !is_hidden(&hidden, Some(&e.id), Some(&e.uri)));
        }
        if let Some(episodes) = &mut card.episodes {
            episodes.retain(|e| !episode_ids(e).iter().any(|id| hidden.contains(id)));
            if episodes.is_empty() {
                card.episodes = None;
            }
        }
        if let Some(post) = &mut card.post {
            if post
                .quoted
                .as_ref()
                .is_some_and(|q| is_hidden(&hidden, None, Some(&q.url)))
            {
                post.quoted = None;
            }
        }
        for field in credited(&hidden, &card.credits) {
            match field {
                CreditField::Image => card.image = None,
                CreditField::Description => card.description = None,
                CreditField::Labels => card.labels = card.labels.take().map(|_| vec![]),
                // They are facts of a read, which takes them out ([`strip_detail`]).
                CreditField::Genre | CreditField::Rating => continue,
            }
            card.credits.retain(|c| c.field != field);
        }
    }
    Ok(())
}
/// [`strip`] for a list of episodes.
pub(crate) async fn strip_episodes(
    pool: &PgPool,
    episodes: &mut Vec<crate::episodes::Episode>,
) -> Result<(), ApiError> {
    if episodes.is_empty() || !any(pool).await? {
        return Ok(());
    }
    let named: Vec<String> = episodes.iter().flat_map(episode_ids).collect();
    let hidden = hidden(pool, named).await?;
    if !hidden.is_empty() {
        episodes.retain(|e| !episode_ids(e).iter().any(|id| hidden.contains(id)));
    }
    Ok(())
}
/// [`strip`] for what a read's further fields name; its card is stripped as every card.
pub(crate) async fn strip_detail(
    pool: &PgPool,
    detail: &mut ResourceDetail,
) -> Result<(), ApiError> {
    if !any(pool).await? {
        return Ok(());
    }
    let ResourceDetail { card, details } = detail;
    let mut named = vec![];
    named.extend(details.aliases.iter().flat_map(|uri| link_ids(uri)));
    let related = details.related.iter().filter_map(|r| r.uri.as_deref());
    named.extend(related.flat_map(link_ids));
    named.extend(details.venue.iter().filter_map(|v| v.id.clone()));
    let organizer = details.organizer.iter().filter_map(|o| o.url.as_deref());
    named.extend(organizer.flat_map(link_ids));
    named.extend(card.credits.iter().flat_map(|c| link_ids(&c.source_url)));
    let hidden = hidden(pool, named).await?;
    if hidden.is_empty() {
        return Ok(());
    }
    details
        .aliases
        .retain(|uri| !is_hidden(&hidden, None, Some(uri)));
    details
        .related
        .retain(|r| !is_hidden(&hidden, None, r.uri.as_deref()));
    if let Some(venue) = &mut details.venue {
        if is_hidden(&hidden, venue.id.as_deref(), None) {
            venue.id = None;
        }
    }
    if let Some(organizer) = &mut details.organizer {
        if is_hidden(&hidden, None, organizer.url.as_deref()) {
            organizer.url = None;
        }
    }
    for field in credited(&hidden, &card.credits) {
        let facts: &[&str] = match field {
            CreditField::Genre => &["genre"],
            CreditField::Rating => &["rating", "rating_count"],
            _ => &[],
        };
        for fact in facts {
            details.facts.as_mut().and_then(|f| f.remove(*fact));
        }
        card.credits.retain(|c| c.field != field);
    }
    Ok(())
}

/// How long an order waits for the writers before it.
const ORDER_WAIT: &str = "4s";
/// An order's transaction. It runs alone among the ordered writers, as it writes many rows, and
/// gives up ([`Busy`]) when they or an import hold it off for `wait`: the other writers wait
/// behind it meanwhile.
async fn order_tx(pool: &PgPool, wait: &str) -> Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "SELECT set_config('statement_timeout','4s',true),set_config('lock_timeout',$1,true)",
    )
    .bind(wait)
    .execute(&mut *tx)
    .await?;
    lock_writers(&mut tx, WriteOrder::Exclusive).await?;
    // The importers take no write order. Alone among the writers of cards too, an order never
    // misses or copies a card an import is writing; readers go on.
    sqlx::query("LOCK TABLE catalogue_card IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
/// The item `named` is: its root link's ID, and that link when it is known. `None` for an ID no
/// link or card has.
async fn item_of(
    tx: &mut Transaction<'_, Postgres>,
    named: &Named,
) -> Result<Option<(String, String)>> {
    for id in names(named)? {
        let found: Option<(String, String)> = sqlx::query_as("SELECT r.id,r.uri FROM resource r WHERE r.id=coalesce((SELECT root_id FROM resource_alias WHERE alias_id=$1),$1)")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
        if found.is_some() {
            return Ok(found);
        }
    }
    match named {
        // A link nobody shared, or one this instance never saw: it is its own root.
        Named::Uri(uri) => {
            let root = crate::alias::root(uri).map_or_else(|| uri.clone(), |a| a.root);
            let (id, uri, _) = model::identity(&root)?;
            Ok(Some((id, uri)))
        }
        Named::Id(id) => {
            let held: Option<String> = sqlx::query_scalar(
                "SELECT uri FROM suppression_address WHERE address_id=$1 LIMIT 1",
            )
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some(uri) = held {
                return Ok(Some((id.clone(), uri)));
            }
            let own = cards(tx, std::slice::from_ref(id), &[]).await?;
            Ok(own.into_iter().find_map(|CardRow { uri, .. }| {
                let (own, uri, _) = model::identity(&uri).ok()?;
                (own == *id).then_some((own, uri))
            }))
        }
    }
}
/// A catalogue card, set apart or not. `card` is its name whatever import wrote it.
#[derive(sqlx::FromRow)]
struct CardRow {
    id: i64,
    card: String,
    uri: String,
}
/// The catalogue cards whose own link is one of the links `ids` / `uris`, or that one of them is
/// built from; of any catalogue, one that is off among them, and those another order set apart.
async fn cards(
    tx: &mut Transaction<'_, Postgres>,
    ids: &[String],
    uris: &[String],
) -> Result<Vec<CardRow>> {
    let mut found: Vec<CardRow> = sqlx::query_as("SELECT id,catalogue||':'||source_id AS card,uri FROM catalogue_card WHERE uri=ANY($1) UNION SELECT c.id,c.catalogue||':'||c.source_id,c.uri FROM resource r JOIN catalogue_card c ON c.id=r.catalogue_card WHERE r.id=ANY($2) UNION SELECT c.id,c.catalogue||':'||c.source_id,c.uri FROM suppressed_card c WHERE c.uri=ANY($1) OR c.uri IN (SELECT uri FROM suppression_address WHERE address_id=ANY($2)) OR c.catalogue||':'||c.source_id IN (SELECT card FROM suppression_address WHERE address_id=ANY($2) AND card IS NOT NULL)")
        .bind(uris)
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    // By the `url:` key through its index, never across the table (`store::key_reads`).
    sqlx::query(
        "SELECT set_config('enable_indexscan','off',true),set_config('enable_seqscan','off',true)",
    )
    .execute(&mut **tx)
    .await?;
    for id in ids {
        let keyed: Vec<CardRow> = sqlx::query_as(
            "SELECT id,catalogue||':'||source_id AS card,uri FROM catalogue_card WHERE keys @> ARRAY['url:'||$1]::text[]",
        )
        .bind(id)
        .fetch_all(&mut **tx)
        .await?;
        found.extend(
            keyed
                .into_iter()
                .filter(|c| own_id(&c.uri).as_deref() == Some(id)),
        );
    }
    sqlx::query(
        "SELECT set_config('enable_indexscan','on',true),set_config('enable_seqscan','on',true)",
    )
    .execute(&mut **tx)
    .await?;
    Ok(found)
}
/// Addresses (`id`, `uri`), each with the card its link is built from.
type Addresses = BTreeMap<(String, String), Option<String>>;
/// Every address that shows the item: the link `id`, its aliases, the catalogue cards those are,
/// and every link built from one of the cards, with its aliases; and those cards.
async fn addresses(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    uri: &str,
) -> Result<(Addresses, Vec<String>)> {
    let mut all = Addresses::from([((id.to_owned(), uri.to_owned()), None)]);
    add_aliases(tx, &mut all).await?;
    let (ids, uris): (Vec<String>, Vec<String>) = all.keys().cloned().unzip();
    let cards = cards(tx, &ids, &uris).await?;
    for card in &cards {
        if let Some(id) = own_id(&card.uri) {
            all.entry((id, card.uri.clone())).or_default();
        }
    }
    let (ids, names): (Vec<i64>, Vec<String>) = cards.into_iter().map(|c| (c.id, c.card)).unzip();
    // The rows built from them, and those that were when an order set the card apart.
    let built: Vec<(String, String, String)> = sqlx::query_as("SELECT r.id,r.uri,c.card FROM unnest($1::bigint[],$2::text[]) c(id,card) JOIN resource r ON r.catalogue_card=c.id UNION SELECT address_id,uri,card FROM suppression_address WHERE card=ANY($2)")
        .bind(&ids)
        .bind(&names)
        .fetch_all(&mut **tx)
        .await?;
    for (id, uri, card) in built {
        all.insert((id, uri), Some(card));
    }
    add_aliases(tx, &mut all).await?;
    Ok((all, names))
}
async fn add_aliases(tx: &mut Transaction<'_, Postgres>, all: &mut Addresses) -> Result<()> {
    let aliases: Vec<(String, String)> = sqlx::query_as("SELECT r.id,r.uri FROM resource_alias a JOIN resource r ON r.id=a.alias_id WHERE a.root_id=ANY($1)")
        .bind(all.keys().map(|(id, _)| id.clone()).collect::<Vec<_>>())
        .fetch_all(&mut **tx)
        .await?;
    for alias in aliases {
        all.entry(alias).or_default();
    }
    Ok(())
}
async fn log(
    tx: &mut Transaction<'_, Postgres>,
    entry: &str,
    action: &str,
    item: &str,
    source: Source,
    reason: &str,
) -> Result<()> {
    sqlx::query("INSERT INTO suppression_log(entry,action,item_id,source,reason) VALUES($1::uuid,$2,$3,$4,$5)")
        .bind(entry)
        .bind(action)
        .bind(item)
        .bind(source.name())
        .bind(reason)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
/// Take `named` down for `source`, and with `group` every member of its group, each as an item of
/// its own. The items; empty for an ID nothing has. The same order again changes nothing but the
/// addresses found since; one with another reason changes the reason.
pub async fn suppress(
    pool: &PgPool,
    named: &Named,
    source: Source,
    reason: Reason,
    group: bool,
) -> Result<Vec<Item>> {
    suppress_in(pool, named, source, reason, group)
        .await
        .map_err(busy)
}
async fn suppress_in(
    pool: &PgPool,
    named: &Named,
    source: Source,
    reason: Reason,
    group: bool,
) -> Result<Vec<Item>> {
    let mut tx = order_tx(pool, ORDER_WAIT).await?;
    let Some((id, uri)) = item_of(&mut tx, named).await? else {
        return Ok(vec![]);
    };
    let mut items = vec![(id.clone(), uri)];
    if group {
        items.extend(sqlx::query_as::<_, (String, String)>("SELECT DISTINCT r.id,r.uri FROM group_unit me JOIN group_unit u ON u.group_id=me.group_id JOIN resource r ON r.id=u.resource_id WHERE me.resource_id=$1 AND r.id<>$1 ORDER BY r.id")
            .bind(&id)
            .fetch_all(&mut *tx)
            .await?);
    }
    for (id, uri) in &items {
        let (all, cards) = addresses(&mut tx, id, uri).await?;
        let (links, built): (Vec<(String, String)>, Vec<Option<String>>) = all.into_iter().unzip();
        let (ids, uris): (Vec<String>, Vec<String>) = links.into_iter().unzip();
        sqlx::query("INSERT INTO suppression_address AS s(address_id,item_id,uri,card) SELECT a,$2,u,c FROM unnest($1::text[],$3::text[],$4::text[]) x(a,u,c) ON CONFLICT(address_id,item_id,uri) DO UPDATE SET card=excluded.card WHERE excluded.card IS NOT NULL AND s.card IS DISTINCT FROM excluded.card")
            .bind(&ids)
            .bind(id)
            .bind(&uris)
            .bind(&built)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO suppression_card(card,item_id) SELECT DISTINCT c,$2 FROM unnest($1::text[]) c ON CONFLICT DO NOTHING")
            .bind(&cards)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE resource SET suppressed=true WHERE id IN (SELECT id FROM resource WHERE id=ANY($1) AND NOT suppressed ORDER BY id FOR UPDATE)")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT hold_suppressed_cards($1)")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // No row comes back when the source's order already gives this reason.
        let entry: Option<String> = sqlx::query_scalar("INSERT INTO suppression AS s(item_id,source,reason) VALUES($1,$2,$3) ON CONFLICT(item_id,source) DO UPDATE SET reason=excluded.reason WHERE s.reason<>excluded.reason RETURNING entry::text")
            .bind(id)
            .bind(source.name())
            .bind(reason.name())
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(entry) = entry {
            log(&mut tx, &entry, "suppressed", id, source, reason.name()).await?;
        }
    }
    let ids: Vec<String> = items.into_iter().map(|(id, _)| id).collect();
    let items = read_items(&mut tx, &ids).await?;
    tx.commit().await?;
    for item in &items {
        tracing::info!(item_id = %item.id, source = source.name(), reason = reason.name(), addresses = item.uris.len(), "item suppressed");
    }
    Ok(items)
}
/// Lift `source`'s order on `named`: the item, which stays down while another source holds it.
/// `None` when `source` has no order on it.
pub async fn lift(pool: &PgPool, named: &Named, source: Source) -> Result<Option<Item>> {
    lift_in(pool, named, source).await.map_err(busy)
}
async fn lift_in(pool: &PgPool, named: &Named, source: Source) -> Result<Option<Item>> {
    let mut tx = order_tx(pool, ORDER_WAIT).await?;
    let mut ids = names(named)?;
    let roots: Vec<String> =
        sqlx::query_scalar("SELECT root_id FROM resource_alias WHERE alias_id=ANY($1)")
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?;
    ids.extend(roots);
    // The item itself, else the one this address is down for.
    let found: Option<(String, String, String)> = sqlx::query_as("SELECT item_id,entry::text,reason FROM suppression WHERE source=$2 AND (item_id=ANY($1) OR item_id IN (SELECT item_id FROM suppression_address WHERE address_id=ANY($1))) ORDER BY item_id=ANY($1) DESC,item_id LIMIT 1")
        .bind(&ids)
        .bind(source.name())
        .fetch_optional(&mut *tx)
        .await?;
    let Some((id, entry, reason)) = found else {
        return Ok(None);
    };
    sqlx::query("DELETE FROM suppression WHERE item_id=$1 AND source=$2")
        .bind(&id)
        .bind(source.name())
        .execute(&mut *tx)
        .await?;
    log(&mut tx, &entry, "lifted", &id, source, &reason).await?;
    let mut item = read_items(&mut tx, std::slice::from_ref(&id))
        .await?
        .remove(0);
    if item.orders.is_empty() {
        let freed: Vec<String> = sqlx::query_scalar(
            "DELETE FROM suppression_address WHERE item_id=$1 RETURNING address_id",
        )
        .bind(&id)
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM suppression_card WHERE item_id=$1")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        // The cards first: a link built from one finds it when it is checked again.
        sqlx::query("SELECT release_suppressed_cards()")
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE resource SET suppressed=false WHERE id IN (SELECT r.id FROM resource r WHERE r.id=ANY($1) AND r.suppressed AND NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=r.id) ORDER BY r.id FOR UPDATE)")
            .bind(&freed)
            .execute(&mut *tx)
            .await?;
        // Another item's order may hold the same address.
        item.suppressed = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM suppression_address WHERE address_id=$1)",
        )
        .bind(&id)
        .fetch_one(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    tracing::info!(item_id = %id, source = source.name(), still_suppressed = item.suppressed, "suppression lifted");
    Ok(Some(item))
}
/// `ids` as items, in their order.
async fn read_items(tx: &mut Transaction<'_, Postgres>, ids: &[String]) -> Result<Vec<Item>> {
    let mut items = vec![];
    for id in ids {
        let orders: Vec<Order> = sqlx::query_as(
            "SELECT source,reason,suppressed_at FROM suppression WHERE item_id=$1 ORDER BY source",
        )
        .bind(id)
        .fetch_all(&mut **tx)
        .await?;
        let uris: Vec<String> =
            sqlx::query_scalar("SELECT uri FROM suppression_address WHERE item_id=$1 ORDER BY uri")
                .bind(id)
                .fetch_all(&mut **tx)
                .await?;
        items.push(Item {
            id: id.clone(),
            suppressed: !orders.is_empty(),
            orders,
            uris,
        });
    }
    Ok(items)
}
/// The items that are down, by ID after `after`, at most `limit`.
pub async fn list(pool: &PgPool, after: Option<&str>, limit: i64) -> Result<Vec<Item>> {
    let mut tx = pool.begin().await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT item_id FROM suppression WHERE item_id>$1 ORDER BY item_id LIMIT $2",
    )
    .bind(after.unwrap_or_default())
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    let items = read_items(&mut tx, &ids).await?;
    tx.commit().await?;
    Ok(items)
}
/// The log before line `before`, newest first, at most `limit`.
pub async fn log_page(pool: &PgPool, before: Option<i64>, limit: i64) -> Result<Vec<LogLine>> {
    Ok(sqlx::query_as("SELECT seq,entry::text AS entry,action,item_id,source,reason,done_at FROM suppression_log WHERE $1::bigint IS NULL OR seq<$1 ORDER BY seq DESC LIMIT $2")
        .bind(before)
        .bind(limit)
        .fetch_all(pool)
        .await?)
}

/// The aliases an item that is down has gained.
const NEW_ALIASES: &str = "SELECT a.alias_id,s.item_id,r.uri FROM suppression_address s JOIN resource_alias a ON a.root_id=s.address_id JOIN resource r ON r.id=a.alias_id WHERE NOT EXISTS(SELECT 1 FROM suppression_address x WHERE x.address_id=a.alias_id AND x.item_id=s.item_id)";
/// The links stored while an order on them was being written.
const MISSED_LINKS: &str = "SELECT r.id FROM resource r JOIN suppression_address s ON s.address_id=r.id WHERE NOT r.suppressed";
/// The links stored while one was being lifted.
const FREED_LINKS: &str = "SELECT r.id FROM resource r WHERE r.suppressed AND NOT EXISTS(SELECT 1 FROM suppression_address s WHERE s.address_id=r.id)";
/// The catalogue cards written while an order on them was.
const MISSED_CARDS: &str = "SELECT 1 FROM suppression_address s JOIN catalogue_card c ON c.uri=s.uri UNION ALL SELECT 1 FROM suppression_card s JOIN catalogue_card c ON c.catalogue=split_part(s.card,':',1) AND c.source_id=substr(s.card,strpos(s.card,':')+1)";
/// Every minute: what was written at the same moment as an order, and what changed since. A new
/// alias of an item that is down is down; a row or a card that missed an order's commit is taken
/// down, and one that missed a lift is back. Writes nothing while all is in place. The rows it
/// changed.
pub async fn sweep(pool: &PgPool) -> Result<u64> {
    // Read first: the write order is taken alone only when there is something to write.
    let any: bool = sqlx::query_scalar(&format!("SELECT EXISTS({NEW_ALIASES}) OR EXISTS({MISSED_LINKS}) OR EXISTS({FREED_LINKS}) OR EXISTS({MISSED_CARDS}) OR EXISTS(SELECT 1 FROM freed_card)"))
        .fetch_one(pool)
        .await?;
    if !any {
        return Ok(0);
    }
    // It runs again in a minute, so it holds the other writers up for less.
    let mut tx = order_tx(pool, "1s").await.map_err(busy)?;
    crate::store::note_search_write(&mut tx).await?;
    let mut changed = sqlx::query(&format!(
        "INSERT INTO suppression_address(address_id,item_id,uri) {NEW_ALIASES} ON CONFLICT DO NOTHING"
    ))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    for (links, down) in [(MISSED_LINKS, true), (FREED_LINKS, false)] {
        changed += sqlx::query(&format!(
            "UPDATE resource SET suppressed=$1 WHERE id IN ({links})"
        ))
        .bind(down)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    let held: i64 = sqlx::query_scalar("SELECT hold_suppressed_cards(NULL)")
        .fetch_one(&mut *tx)
        .await?;
    let released: i64 = sqlx::query_scalar("SELECT release_suppressed_cards()")
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(changed + (held + released) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An episode is known by every link it lists: one of its other links down takes it out.
    #[sqlx::test(migrations = "../../migrations")]
    async fn an_episode_goes_with_any_of_its_links(pool: PgPool) {
        let item = "https://feeds.example.org/show.xml?guid=ep-1";
        let mut episodes = vec![crate::episodes::Episode {
            id: None,
            uri: "https://show.example.org/episode/1".into(),
            aliases: vec![item.into()],
            name: Some("Episode 1".into()),
            image: None,
            published: None,
            guid: "ep-1".into(),
            stream: None,
        }];
        strip_episodes(&pool, &mut episodes).await.unwrap();
        assert_eq!(episodes.len(), 1);
        let named = Named::Uri(item.into());
        suppress(&pool, &named, Source::Operator, Reason::Other, false)
            .await
            .unwrap();
        strip_episodes(&pool, &mut episodes).await.unwrap();
        assert!(episodes.is_empty());
    }
}
