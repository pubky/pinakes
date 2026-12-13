//! The `musicbrainz` also-on source.
use crate::{
    also_on::{Context, Found, Link, Source, Subject},
    hubs::{self, musicbrainz, wikidata, MbKind},
    music::{self, discogs, Level},
};
use anyhow::Result;
use async_trait::async_trait;

use crate::music_sources::*;

/// At most this many releases of one link are read to find the release group they share.
const MAX_EDITIONS: usize = 4;
/// MusicBrainz relations of an exact link.
pub struct MusicBrainzSource;
#[async_trait]
impl Source for MusicBrainzSource {
    fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
        crate::music_sources::KEY_FORMS
    }
    fn id(&self) -> &'static str {
        "musicbrainz"
    }
    fn applies(&self, subject: &Subject) -> bool {
        music::parse(&subject.uri).is_some_and(|l| join_level(&l).is_some())
    }
    async fn prefetch(&self, cx: &Context, uris: &[String]) {
        let links: Vec<String> = uris
            .iter()
            .filter_map(|u| music::parse(u))
            .filter(|l| join_level(l).is_some())
            .map(|l| l.canonical)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if links.len() > 1 {
            let base = cx.config.also_on.musicbrainz_base();
            if let Err(error) = musicbrainz::prefetch_urls(&cx.egress, base, &links).await {
                tracing::debug!(
                    kind = crate::resolver::error_class(&error),
                    "batched MusicBrainz lookup failed; links ask alone"
                );
            }
        }
    }
    async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<Found> {
        crate::also_on::unless_over_cap(self.read(cx, subject).await, Found::default)
    }
}
impl MusicBrainzSource {
    async fn read(&self, cx: &Context, subject: &Subject) -> Result<Found> {
        let Some(link) = music::parse(&subject.uri) else {
            return Ok(Found::default());
        };
        let Some(level) = join_level(&link) else {
            return Ok(Found::default());
        };
        let base = cx.config.also_on.musicbrainz_base();
        let targets = musicbrainz::url(&cx.egress, base, &link.canonical)
            .await?
            .map(|t| t.targets)
            .unwrap_or_default();
        let at = |kind: MbKind| -> Vec<String> {
            targets
                .iter()
                .filter(|(k, _)| *k == kind)
                .map(|(_, id)| id.clone())
                .collect()
        };
        // Exactly one entity at the link's level; several are ambiguous and join nothing,
        // except releases of one release group. A Discogs master is a release group and a
        // Discogs release its releases, never across.
        let discogs = discogs::of_link(&link).map(|(kind, _)| kind);
        let (mut kind, mut ids) = match level {
            Level::Track => (MbKind::Recording, at(MbKind::Recording)),
            Level::Artist => (MbKind::Artist, at(MbKind::Artist)),
            _ => match (discogs, at(MbKind::Release)) {
                (Some(discogs::Kind::Master), _) => {
                    (MbKind::ReleaseGroup, at(MbKind::ReleaseGroup))
                }
                (None, releases) if releases.is_empty() => {
                    (MbKind::ReleaseGroup, at(MbKind::ReleaseGroup))
                }
                (_, releases) => (MbKind::Release, releases),
            },
        };
        // A track MusicBrainz does not relate the URL to: the one recording its page's own ISRC
        // is on, the duplicates that agree as one recording, or the one of several its length
        // picks (`isrc_match`). A picked recording's shared ISRC stays a fact: it names the
        // other recordings too.
        let by_url = !ids.is_empty();
        let mut shared = vec![];
        if kind == MbKind::Recording && ids.is_empty() {
            if let Some(isrc) = own_isrc(subject) {
                match isrc_match(cx, &isrc, page_duration(subject)).await? {
                    IsrcMatch::One(mbid) => ids = vec![mbid],
                    IsrcMatch::Duplicates { standing, members } => {
                        return duplicates_found(cx, base, &standing, &members, &isrc, level).await;
                    }
                    // The pick itself is read: its links and facts, keyed (and its MBID kept as
                    // `mbid_was`) as the recording that stands for its duplicates.
                    IsrcMatch::Picked { pick, .. } => {
                        ids = vec![pick];
                        shared.push(isrc);
                    }
                    IsrcMatch::Unknown | IsrcMatch::Shared => {}
                }
            }
        }
        // An album MusicBrainz does not relate the URL to: the releases carrying its barcode keys
        // (TIDAL's own record, or a service's from an earlier run), one or editions of one
        // release group, as a related URL would name them. Never a barcode this source keyed
        // itself: that would re-find a release after an editor removed its URL relation. Never
        // for a Discogs master either: it is a release group, and barcodes name releases.
        if level == Level::Album && ids.is_empty() && discogs != Some(discogs::Kind::Master) {
            let barcodes: Vec<&str> = subject
                .keys
                .iter()
                .filter(|(_, source)| !source.starts_with("musicbrainz"))
                .filter_map(|(key, _)| key.strip_prefix("upc:"))
                .take(2)
                .collect();
            let mut releases = std::collections::BTreeSet::new();
            for upc in barcodes {
                releases.extend(musicbrainz::barcode(&cx.egress, base, upc).await?);
            }
            if !releases.is_empty() {
                kind = MbKind::Release;
                ids = releases.into_iter().collect();
            }
        }
        if ids.is_empty() || ids.len() > 1 && (kind != MbKind::Release || ids.len() > MAX_EDITIONS)
        {
            return Ok(Found::default());
        }
        // A music video: the one recording MusicBrainz relates the link to (by its URL, not by an
        // ISRC) is a video, and MusicBrainz names the one song it is the music video of
        // (`song_of_video`). The link then counts as that song's recording (its keys, ISRCs, facts
        // and service pages, as a link to the song has them); the video's own MBID stays a fact
        // (`video_mbid`, searchable as `key=mbid:`) and its length the `duration`. The card keeps
        // its type. A song that can't be read (no keys, or a read over the cap) leaves the link its
        // video's recording.
        let mut video = None;
        if let (MbKind::Recording, [one], true) =
            (kind, ids.as_slice(), shared.is_empty() && by_url)
        {
            if let Some((song, entity)) = song_of_video(&cx.egress, base, one).await? {
                video = Some(entity);
                ids = vec![song];
            }
        }
        let read = entities_found(
            cx,
            base,
            kind,
            &ids,
            level,
            discogs == Some(discogs::Kind::Release),
            &shared,
        )
        .await;
        // The song's read over MusicBrainz's cap is a song that can't be read (below).
        let mut found = if video.is_some() {
            secondary(read)?.unwrap_or_default()
        } else {
            read?
        };
        if let Some(video) = video {
            if found.keys.is_empty() {
                found = entities_found(
                    cx,
                    base,
                    kind,
                    std::slice::from_ref(&video.mbid),
                    level,
                    false,
                    &shared,
                )
                .await?;
            } else {
                found.facts.retain(|f| f.name != "duration");
                found.facts.extend(video.length_ms.map(|ms| {
                    crate::also_on::Fact::new("duration", ((ms + 500) / 1000).to_string())
                }));
                found
                    .facts
                    .push(crate::also_on::Fact::new("video_mbid", &video.mbid));
            }
        }
        // The card's genres, as the entity's own MusicBrainz page shows them (an album's: its
        // release group's), within the enrichment's time (`limits.music_enrichment_timeout_ms`).
        // A MusicBrainz or Wikidata read that fails for now, or runs out of time, is logged and
        // counted (a read that runs out of time for the service it was waiting on) as the page's
        // enrichment logs it; the genres this source recorded before stay (`Found::keep_facts`)
        // while the keys and links found replace theirs, and the run comes back after the
        // service's wait, unless asking again would end the same way (`media::lasting`). Boxed:
        // their state machines stay off the lookup's stack.
        if !found.keys.is_empty() {
            let mbid = ids.first().cloned().unwrap_or_default();
            let budget =
                std::time::Duration::from_millis(cx.config.web.music_enrichment_timeout_ms);
            // Set once MusicBrainz's entity is read and Wikidata's reads begin.
            let at_wikidata = std::sync::atomic::AtomicBool::new(false);
            let genres = tokio::time::timeout(
                budget,
                Box::pin(async {
                    match genre_entity(cx, base, kind, &ids)
                        .await
                        .map_err(|error| ("musicbrainz", "musicbrainz_genres", error))?
                    {
                        Some(entity) => {
                            at_wikidata.store(true, std::sync::atomic::Ordering::Relaxed);
                            genre_facts(cx, &entity)
                                .await
                                .map_err(|(step, error)| ("wikidata", step, error))
                        }
                        None => Ok(vec![]),
                    }
                }),
            )
            .await;
            // `Some` when the genres were not read: with the wait after which the run comes back.
            let failed = match genres {
                Ok(Ok(facts)) => {
                    found.facts.extend(facts);
                    None
                }
                Ok(Err((service, step, error))) => {
                    crate::music_enrichment::unread(&mbid, step, &error);
                    crate::telemetry::also_on_service_error(
                        service,
                        crate::resolver::error_class(&error),
                    );
                    Some(
                        (!crate::also_on::media::lasting(&error))
                            .then(|| crate::also_on::media::retry_wait(&error)),
                    )
                }
                Err(_) => {
                    let service = if at_wikidata.load(std::sync::atomic::Ordering::Relaxed) {
                        "wikidata"
                    } else {
                        "musicbrainz"
                    };
                    crate::music_enrichment::timed_out(&mbid, "genres");
                    crate::telemetry::also_on_service_error(service, "timeout");
                    Some(Some(crate::also_on::media::retry_wait(&anyhow::anyhow!(
                        "timed out"
                    ))))
                }
            };
            if let Some(wait) = failed {
                if let Some(wait) = wait {
                    found.retry_after = Some(std::time::Duration::from_secs(wait));
                }
                found.keep_facts = vec![
                    "genre".into(),
                    crate::music_sources::GENRE_CREDIT_FACT.into(),
                ];
            }
        }
        // A Discogs master is a release group, whose MusicBrainz entry names no service pages
        // (its editions have them): the one Wikidata item MusicBrainz relates it to names the
        // album's, when the item names this release group back. The entity is the read above.
        if let ([group], Some(discogs::Kind::Master), false) =
            (ids.as_slice(), discogs, found.keys.is_empty())
        {
            if let Some(entity) = musicbrainz::entity(&cx.egress, base, kind, group).await? {
                let named = hubs::key::mb(MbKind::ReleaseGroup, &entity.mbid);
                for mut link in album_item_links(cx, &entity).await? {
                    if !found.links.iter().any(|l| l.uri == link.uri) {
                        link.key.clone_from(&named);
                        found.links.push(link);
                    }
                }
            }
        }
        Ok(found)
    }
}

/// The entity whose genres a link's card takes ([`genre_facts`]): the one entity the link is
/// (read again from the egress's cache), or for releases (an album, its editions) the release
/// group they all belong to. `None` when there is no such one entity, or MusicBrainz has none.
async fn genre_entity(
    cx: &Context,
    base: &str,
    kind: MbKind,
    ids: &[String],
) -> Result<Option<musicbrainz::Entity>> {
    let entity = |kind: MbKind, id: String| async move {
        secondary(musicbrainz::entity(&cx.egress, base, kind, &id).await).map(Option::flatten)
    };
    match (kind, ids) {
        (MbKind::Release, [_, ..]) => {
            let mut group = None;
            for id in ids {
                let Some(release) = entity(MbKind::Release, id.clone()).await? else {
                    return Ok(None);
                };
                match (&group, release.release_group) {
                    (_, None) => return Ok(None),
                    (None, Some(g)) => group = Some(g),
                    (Some(seen), Some(g)) if *seen != g => return Ok(None),
                    _ => {}
                }
            }
            match group {
                Some(group) => entity(MbKind::ReleaseGroup, group).await,
                None => Ok(None),
            }
        }
        (_, [one]) => entity(kind, one.clone()).await,
        _ => Ok(None),
    }
}

/// The album pages of the one Wikidata item a release group's MusicBrainz entry relates it to,
/// when that item names the release group back (P436) and no other.
async fn album_item_links(cx: &Context, group: &musicbrainz::Entity) -> Result<Vec<Link>> {
    let mut qids: Vec<String> = group
        .urls
        .iter()
        .filter_map(|u| crate::lookups::wikidata::wikidata_item(&u.url))
        .collect();
    qids.sort();
    qids.dedup();
    let [qid] = qids.as_slice() else {
        return Ok(vec![]);
    };
    let items = wikidata::items(&cx.egress, std::slice::from_ref(qid)).await?;
    let Some(item) = items.iter().find(|i| &i.qid == qid) else {
        return Ok(vec![]);
    };
    if !wikidata::only_value(item, "P436", &group.mbid, crate::links::is_mbid) {
        return Ok(vec![]);
    }
    Ok(item_links(item, Level::Album))
}
