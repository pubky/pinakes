//! The hub clients through Egress, against recorded MusicBrainz and Wikidata answers.
mod common;
use common::{hubs_fixture as fixture, media::PublicDns};
use pinakes_core::test_support::{has_also_on, needs_also_on};
use pinakes_core::{
    also_on,
    api::{self, AppState},
    config::Config,
    hubs::{musicbrainz, wikidata, MbKind},
    model::ResourceMeta,
    resolver::{
        egress::{Egress, FetchOptions, Fetched, Transport},
        RetryLater,
    },
    store,
};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

/// Answers by the request's path and query, from `tests/fixtures/hubs`; records each request.
struct Recorded {
    seen: Mutex<Vec<String>>,
}
/// MusicBrainz's answer to one URL lookup.
fn mb_url(resource: &str) -> (u16, Vec<u8>) {
    match resource {
        "https://open.spotify.com/track/6LgJvl0Xdtc73RJ1mmpotq" => {
            (200, fixture("mb-url-spotify-track.json"))
        }
        "https://busy.example/x" => (503, fixture("mb-503.json")),
        "https://limited.example/x" => (429, fixture("mb-503.json")),
        "https://open.spotify.com/album/6dVIqQ8qmQ5GBnJ9shOYGE" => {
            (200, fixture("mb-url-spotify-album.json"))
        }
        "https://www.discogs.com/master/21491" => {
            (200, fixture("mb-url-discogs-master-21491.json"))
        }
        "https://www.discogs.com/artist/3840" => (200, fixture("mb-url-discogs-artist-3840.json")),
        // A Discogs release MusicBrainz relates to two releases of different release groups.
        "https://www.discogs.com/release/1" => (
            200,
            serde_json::to_vec(&serde_json::json!({"resource": resource, "relations": [
                {"type": "discogs", "target-type": "release", "ended": false,
                 "release": {"id": "425d8db9-88a3-31e2-bd23-b1a967626dd5"}},
                {"type": "discogs", "target-type": "release", "ended": false,
                 "release": {"id": "132919b9-60a8-4835-884f-3a943ba587bf"}}
            ]}))
            .unwrap(),
        ),
        "https://www.discogs.com/release/83182" => {
            (200, fixture("mb-url-discogs-release-83182.json"))
        }
        "https://tidal.com/artist/64518" => (200, fixture("mb-url-tidal-artist-64518.json")),
        "https://tidal.com/track/567396540" => (200, fixture("mb-url-tidal-567396540.json")),
        // Radiohead's Songkick artist page, as MusicBrainz stores it; one MusicBrainz is busy on.
        "https://www.songkick.com/artists/253846" => (200, fixture("mb-url-songkick-253846.json")),
        "https://www.songkick.com/artists/503503" => (503, fixture("mb-503.json")),
        // Dracula: two releases ("Dracula", "Dracula (remix)") of one release group.
        "https://tidal.com/album/495402659" => (200, fixture("mb-url-tidal-495402659.json")),
        // A track MusicBrainz relates to recording …71, whose one ISRC it shares with a recording
        // whose record is over MusicBrainz's cap.
        "https://tidal.com/track/1000071" => (
            200,
            serde_json::to_vec(&serde_json::json!({"resource": resource, "relations": [
                {"type": "streaming", "target-type": "recording", "ended": false,
                 "recording": {"id": "00000000-0000-4000-8000-000000000071"}}
            ]}))
            .unwrap(),
        ),
        // A track MusicBrainz relates to the edit of "Never Gonna Give You Up", which shares its
        // ISRC with the album version.
        "https://tidal.com/track/491206015" => (
            200,
            serde_json::to_vec(&serde_json::json!({"resource": resource, "relations": [
                {"type": "streaming", "target-type": "recording", "ended": false,
                 "recording": {"id": "e00ebb77-541e-41f3-86ba-a90530414922"}}
            ]}))
            .unwrap(),
        ),
        // A track MusicBrainz relates to recording …36, whose fifth ISRC it shares with …35.
        "https://tidal.com/track/1000005" => (
            200,
            serde_json::to_vec(&serde_json::json!({"resource": resource, "relations": [
                {"type": "streaming", "target-type": "recording", "ended": false,
                 "recording": {"id": "00000000-0000-4000-8000-000000000036"}}
            ]}))
            .unwrap(),
        ),
        "https://www.youtube.com/watch?v=fJ9rUzIMcZQ" => {
            (200, fixture("mb-url-youtube-fJ9rUzIMcZQ.json"))
        }
        "https://www.youtube.com/watch?v=74NluS3jzTo" => {
            (200, fixture("mb-url-youtube-74NluS3jzTo.json"))
        }
        // A music video whose song MusicBrainz names but can't give (…a2 answers 404).
        "https://www.youtube.com/watch?v=zzzzzzzzza1" => (
            200,
            serde_json::to_vec(&serde_json::json!({"resource": resource, "relations": [
                {"type": "free streaming", "target-type": "recording", "ended": false,
                 "recording": {"id": "00000000-0000-4000-8000-0000000000a1", "video": true}}
            ]}))
            .unwrap(),
        ),
        _ => (404, fixture("mb-url-unknown.json")),
    }
}
#[async_trait::async_trait]
impl Transport for Recorded {
    async fn get(&self, url: &url::Url, addresses: &[SocketAddr]) -> anyhow::Result<Fetched> {
        self.get_with(url, addresses, &FetchOptions::default())
            .await
    }
    async fn get_with(
        &self,
        url: &url::Url,
        _: &[SocketAddr],
        options: &FetchOptions,
    ) -> anyhow::Result<Fetched> {
        // The original-album read of recording …71 (a read besides the subject's own record) is
        // over MusicBrainz's cap.
        if url.host_str() == Some("musicbrainz.org")
            && url.path() == "/ws/2/release"
            && url
                .query_pairs()
                .any(|(k, v)| k == "recording" && v == "00000000-0000-4000-8000-000000000071")
        {
            self.seen.lock().unwrap().push(format!(
                "musicbrainz.org{}?{}",
                url.path(),
                url.query().unwrap_or("")
            ));
            return Err(pinakes_core::resolver::egress::BodyTooLarge {
                cap: pinakes_core::hubs::DEFAULT_BODY_CAP,
            }
            .into());
        }
        // An artist whose record is over MusicBrainz's cap, and its page (the card's fallback).
        if url.host_str() == Some("musicbrainz.org")
            && (url.path().ends_with(BIG_BAND) || url.path().ends_with(BIG_RECORDING))
        {
            self.seen
                .lock()
                .unwrap()
                .push(format!("musicbrainz.org{}", url.path()));
            if url.path().starts_with("/ws/2/") {
                return Err(pinakes_core::resolver::egress::BodyTooLarge {
                    cap: pinakes_core::hubs::DEFAULT_BODY_CAP,
                }
                .into());
            }
            return Ok(common::fetched(
                url.clone(),
                200,
                "text/html".into(),
                b"<html><head><title>Big Band</title></head><body></body></html>".to_vec(),
            ));
        }
        // Deezer's own pages, written by hand in their shape: the title, the Open Graph type, and
        // an oEmbed discovery link on its API's host (never followed: another origin).
        if url.host_str() == Some("www.deezer.com") {
            self.seen
                .lock()
                .unwrap()
                .push(format!("www.deezer.com{}", url.path()));
            let body = match url.path() {
                "/album/14879699" => {
                    r#"<html><head><title>OK Computer - Album by Radiohead | Deezer</title><meta property="og:title" content="OK Computer"><meta property="og:type" content="music.album"><meta property="og:url" content="https://www.deezer.com/album/14879699"><link rel="alternate" type="application/json+oembed" href="https://api.deezer.com/oembed?url=https%3A%2F%2Fwww.deezer.com%2Falbum%2F14879699"></head><body></body></html>"#
                }
                other => panic!("unexpected Deezer page {other}"),
            };
            return Ok(common::fetched(
                url.clone(),
                200,
                "text/html".into(),
                body.as_bytes().to_vec(),
            ));
        }
        // Spotify's public pages (`editions` reads a card's own track's for its album): none here.
        if url.host_str() == Some("open.spotify.com") {
            return Ok(common::fetched(
                url.clone(),
                404,
                "text/html".into(),
                vec![],
            ));
        }
        // Spotify's token and Web API (`spotify`): one track, written by
        // hand in the API's shape (Spotify refused to answer the owner's app; tests/spotify.rs).
        if let Some(host @ ("accounts.spotify.com" | "api.spotify.com")) = url.host_str() {
            self.seen
                .lock()
                .unwrap()
                .push(format!("{host}{}", url.path()));
            assert!(options.sensitive);
            let (status, body) = match url.path() {
                "/api/token" => (
                    200,
                    serde_json::json!({"access_token": "hubs-token", "expires_in": 3600}),
                ),
                "/v1/tracks/7tFiyTwD0nx5a1eklYtX2J" => (
                    200,
                    serde_json::json!({
                        "id": "7tFiyTwD0nx5a1eklYtX2J", "type": "track",
                        "name": "Bohemian Rhapsody - Remastered 2011", "duration_ms": 354_320,
                        "external_ids": {"isrc": "GBUM71029604"},
                    }),
                ),
                // The app's owner has no Premium: what Spotify answered the owner's app.
                "/v1/tracks/6LgJvl0Xdtc73RJ1mmpotq" => (
                    403,
                    "Active premium subscription required for the owner of the app.".into(),
                ),
                other => panic!("unexpected Spotify request {other}"),
            };
            return Ok(common::fetched(
                url.clone(),
                status,
                if status == 200 {
                    "application/json"
                } else {
                    "text/plain"
                }
                .into(),
                match body {
                    serde_json::Value::String(text) => text.into_bytes(),
                    json => serde_json::to_vec(&json)?,
                },
            ));
        }
        assert_eq!(options.accept.as_deref(), Some("application/json"));
        // Much-edited Wikidata items and MusicBrainz entities with many links exceed the default
        // cap; their reads may be larger.
        let cap = match url.host_str() {
            Some("www.wikidata.org") => Some(pinakes_core::hubs::DEFAULT_BODY_CAP),
            Some("musicbrainz.org" | "mb-mirror.example") => {
                Some(pinakes_core::hubs::DEFAULT_BODY_CAP)
            }
            _ => None,
        };
        assert_eq!(options.body_cap, cap, "{url}");
        let target = format!(
            "{}{}?{}",
            url.host_str().unwrap_or(""),
            url.path(),
            url.query().unwrap_or("")
        );
        self.seen.lock().unwrap().push(target.clone());
        let query = |k: &str| {
            url.query_pairs()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        let (status, body) = match url.path() {
            // A batch (several `resource`s): MusicBrainz's `urls` list of the links it knows,
            // each as its single lookup answers.
            // Busy as a whole when it is on one of them, or on the batch (777777: busy when the
            // batch asks, not a second later when the link would ask alone). 666666's batch is
            // incomplete: MusicBrainz counts one more than it lists.
            "/ws/2/url" if url.query_pairs().filter(|(k, _)| k == "resource").count() > 1 => {
                let resources: Vec<String> = url
                    .query_pairs()
                    .filter(|(k, _)| k == "resource")
                    .map(|(_, r)| r.into_owned())
                    .collect();
                let has = |n: &str| resources.iter().any(|r| r.ends_with(n));
                // 444444's batch answer is over its read's cap.
                if has("/444444") {
                    return Err(pinakes_core::resolver::egress::BodyTooLarge { cap: 1 }.into());
                }
                if has("/777777") || resources.iter().any(|r| mb_url(r).0 == 503) {
                    (503, fixture("mb-503.json"))
                } else {
                    let urls: Vec<serde_json::Value> = resources
                        .iter()
                        .filter_map(|r| match mb_url(r) {
                            (200, body) => serde_json::from_slice(&body).ok(),
                            _ => None,
                        })
                        .collect();
                    let count = urls.len() + usize::from(has("/666666"));
                    let body =
                        serde_json::json!({"url-offset": 0, "url-count": count, "urls": urls});
                    (200, serde_json::to_vec(&body).unwrap())
                }
            }
            "/ws/2/url" => mb_url(&query("resource")),
            "/ws/2/recording/9f9cf187-d6f9-437f-9d98-d59cdbd52757" => {
                (200, fixture("mb-recording.json"))
            }
            "/ws/2/release/30702389-5c67-4438-9ea0-2351c8de0f1d" => {
                (200, fixture("mb-release.json"))
            }
            "/ws/2/release-group/b1392450-e666-3926-a536-22c65f834433" => {
                (200, fixture("mb-release-group-b1392450.json"))
            }
            "/ws/2/release/425d8db9-88a3-31e2-bd23-b1a967626dd5" => {
                (200, fixture("mb-release-425d8db9.json"))
            }
            // Discogs' API (`/{kind}s/{id}`), recorded for the Discogs source.
            path if url.host_str() == Some("api.discogs.com") => {
                let (kind, id) = path.trim_start_matches('/').split_once("s/").unwrap();
                let file = format!(
                    "{}/tests/fixtures/sources/discogs/{kind}-{id}.json",
                    env!("CARGO_MANIFEST_DIR")
                );
                (200, std::fs::read(file).unwrap())
            }
            "/ws/2/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69" => {
                (200, fixture("mb-recording-b1a9c0e9.json"))
            }
            // Music videos (recorded 2026-12-03): Bohemian Rhapsody's, the music video of
            // b1a9c0e9, and Boards of Canada's, the music video of two songs. Each record, and
            // its recording relations (`inc=recording-rels`).
            "/ws/2/recording/3eea5cf7-feba-49bc-be94-1b155dbcb165" => match query("inc").as_str() {
                "recording-rels" => (200, fixture("mb-recording-rels-3eea5cf7.json")),
                _ => (200, fixture("mb-recording-3eea5cf7.json")),
            },
            "/ws/2/recording/00000000-0000-4000-8000-0000000000a1" => (
                200,
                serde_json::to_vec(&match query("inc").as_str() {
                    "recording-rels" => serde_json::json!({
                        "id": "00000000-0000-4000-8000-0000000000a1", "video": true,
                        "relations": [{"type": "music video", "direction": "backward",
                            "target-type": "recording", "ended": false,
                            "recording": {"id": "00000000-0000-4000-8000-0000000000a2",
                                          "video": false}}]
                    }),
                    _ => serde_json::json!({
                        "id": "00000000-0000-4000-8000-0000000000a1", "title": "A video",
                        "video": true, "length": 200000, "isrcs": [],
                        "relations": [{"type": "free streaming", "target-type": "url",
                            "ended": false,
                            "url": {"resource": "https://www.youtube.com/watch?v=zzzzzzzzza1"}}]
                    }),
                })
                .unwrap(),
            ),
            "/ws/2/recording/00000000-0000-4000-8000-0000000000a2" => {
                (404, br#"{"error":"Not Found"}"#.to_vec())
            }
            "/ws/2/recording/031fa5fa-05a1-4fa8-87e0-ac9978dea987" => match query("inc").as_str() {
                "recording-rels" => (200, fixture("mb-recording-rels-031fa5fa.json")),
                _ => (200, fixture("mb-recording-031fa5fa.json")),
            },
            // An MBID merged into a recording with 32 ISRCs (the facts cap).
            "/ws/2/recording/00000000-0000-4000-8000-00000000000e" => (
                200,
                serde_json::to_vec(&serde_json::json!({
                    "id": "00000000-0000-4000-8000-00000000000f",
                    "title": "Many codes, merged",
                    "isrcs": (10..42).map(|n| format!("AAAAA26000{n}")).collect::<Vec<_>>(),
                    "relations": [],
                }))
                .unwrap(),
            ),
            // An MBID merged into b1a9c0e9: MusicBrainz answers with that recording.
            "/ws/2/recording/00000000-0000-4000-8000-00000000000d" => {
                (200, fixture("mb-recording-b1a9c0e9.json"))
            }
            // A recording with nine ISRCs, the page's own sorting last.
            "/ws/2/isrc/ZZAAA2600010" => (
                200,
                br#"{"isrcs":"ZZAAA2600010","recordings":[{"id":"00000000-0000-4000-8000-000000000009"}]}"#.to_vec(),
            ),
            "/ws/2/recording/00000000-0000-4000-8000-000000000009" => (
                200,
                serde_json::to_vec(&serde_json::json!({
                    "id": "00000000-0000-4000-8000-000000000009",
                    "title": "Many codes",
                    "isrcs": (1..=8).map(|n| format!("AAAAA260000{n}")).chain(["ZZAAA2600010".to_owned()]).collect::<Vec<_>>(),
                    "relations": [],
                }))
                .unwrap(),
            ),
            "/ws/2/artist/a74b1b7f-71a5-4011-9441-d0b5e4122711" => {
                (200, fixture("mb-artist-a74b1b7f.json"))
            }
            // A recording's official albums (its original album).
            "/ws/2/release" if query("recording") == "b1a9c0e9-d987-4042-ae91-78d6a3267d69" => {
                (200, fixture("mb-browse-releases-b1a9c0e9.json"))
            }
            // A search by barcode: HYDRA 3D's, else nothing.
            "/ws/2/release" if query("query").starts_with("barcode:") => {
                if query("query").contains("4018939306052") {
                    (200, fixture("mb-barcode-4018939306052.json"))
                } else {
                    (200, br#"{"count":0,"offset":0,"releases":[]}"#.to_vec())
                }
            }
            "/ws/2/release" => (200, br#"{"release-count":0,"releases":[]}"#.to_vec()),
            // An ISRC on two recordings of different lengths ("Never Gonna Give You Up": the
            // album version and a shorter edit), and those recordings.
            "/ws/2/isrc/GBARL9300135" => (
                200,
                br#"{"isrc":"GBARL9300135","recordings":[{"id":"8f3471b5-7e6a-48da-86a9-c1c07a0f47ae","length":212946,"title":"Never Gonna Give You Up"},{"id":"e00ebb77-541e-41f3-86ba-a90530414922","length":178933,"title":"Never Gonna Give You Up"}]}"#.to_vec(),
            ),
            "/ws/2/recording/8f3471b5-7e6a-48da-86a9-c1c07a0f47ae"
            | "/ws/2/recording/e00ebb77-541e-41f3-86ba-a90530414922" => {
                let album = url.path().ends_with("8f3471b5-7e6a-48da-86a9-c1c07a0f47ae");
                (
                    200,
                    serde_json::to_vec(&serde_json::json!({
                        "id": url.path().trim_start_matches("/ws/2/recording/"),
                        "title": "Never Gonna Give You Up",
                        "length": if album { 212946 } else { 178933 },
                        "isrcs": ["GBARL9300135"],
                        "artist-credit": [{"name": "Rick Astley", "joinphrase": ""}],
                        "relations": [],
                    }))
                    .unwrap(),
                )
            }
            "/ws/2/isrc/GBUM71029604" => (200, fixture("mb-isrc-GBUM71029604.json")),
            "/ws/2/isrc/GBCEE0100112" => (200, fixture("mb-isrc-GBCEE0100112.json")),
            "/ws/2/isrc/GBUM72103841" => (404, fixture("mb-isrc-GBUM72103841.json")),
            // The remaster that shares GBCEE0100112 with b1a9c0e9: the same credit (Queen), the
            // same title once its tags go, 1.5 s shorter: one recording MusicBrainz has not
            // merged (written in the recorded answer's shape).
            "/ws/2/recording/dc2f9b64-2e3f-4a13-a89f-6a1bded55c6f" => (
                200,
                serde_json::to_vec(&serde_json::json!({
                    "id": "dc2f9b64-2e3f-4a13-a89f-6a1bded55c6f",
                    "title": "Bohemian Rhapsody - Digital (remaster)",
                    "length": 353653,
                    "isrcs": ["GBCEE0100112"],
                    "artist-credit": [{"name": "Queen", "joinphrase": "",
                        "artist": {"id": "0383dadf-2a4e-4d10-a46a-e9e041da8eb3", "name": "Queen"}}],
                    "relations": [],
                }))
                .unwrap(),
            ),
            // Walking Disaster (Sum 41): an ISRC on two recordings MusicBrainz has not merged,
            // the same title, credit and album, 0.13 s apart (recorded 2026-11-09).
            "/ws/2/isrc/USUM70740306" => (200, fixture("mb-isrc-USUM70740306.json")),
            "/ws/2/recording/4da0e503-0cef-4dd7-a5b7-b08bea3db145" => {
                (200, fixture("mb-recording-4da0e503.json"))
            }
            "/ws/2/recording/6a5c430a-8035-4217-97ac-ffa395f55bf9" => {
                (200, fixture("mb-recording-6a5c430a.json"))
            }
            // Two recordings of one ISRC that disagree: another artist with the same title and
            // length (…0021, …0022), and the same artist 4.5 s apart (…0023, …0024).
            "/ws/2/isrc/ZZDIS2600001" => (
                200,
                br#"{"isrc":"ZZDIS2600001","recordings":[{"id":"00000000-0000-4000-8000-000000000021","length":286000,"title":"Walking Disaster"},{"id":"00000000-0000-4000-8000-000000000022","length":286000,"title":"Walking Disaster"}]}"#.to_vec(),
            ),
            "/ws/2/isrc/ZZDIS2600002" => (
                200,
                br#"{"isrc":"ZZDIS2600002","recordings":[{"id":"00000000-0000-4000-8000-000000000023","length":286000,"title":"Walking Disaster"},{"id":"00000000-0000-4000-8000-000000000024","length":290500,"title":"Walking Disaster"}]}"#.to_vec(),
            ),
            // Agreeing duplicates in overlapping sets: …32 shares one ISRC with …31 and another
            // with …33 (one recording, …31 stands for all three); …36 shares its fifth ISRC with
            // …35 (…35 stands for both). Every ISRC of a member is read, whichever comes first.
            "/ws/2/isrc/ZZCHN2600001" => (
                200,
                br#"{"isrc":"ZZCHN2600001","recordings":[{"id":"00000000-0000-4000-8000-000000000031","length":200000,"title":"Chain"},{"id":"00000000-0000-4000-8000-000000000032","length":200500,"title":"Chain"}]}"#.to_vec(),
            ),
            "/ws/2/isrc/ZZCHN2600002" => (
                200,
                br#"{"isrc":"ZZCHN2600002","recordings":[{"id":"00000000-0000-4000-8000-000000000032","length":200500,"title":"Chain"},{"id":"00000000-0000-4000-8000-000000000033","length":201000,"title":"Chain"}]}"#.to_vec(),
            ),
            "/ws/2/isrc/ZZCHN2600003" => (
                200,
                br#"{"isrc":"ZZCHN2600003","recordings":[{"id":"00000000-0000-4000-8000-000000000035","length":180000,"title":"Fifth"},{"id":"00000000-0000-4000-8000-000000000036","length":180900,"title":"Fifth"}]}"#.to_vec(),
            ),
            "/ws/2/recording/00000000-0000-4000-8000-000000000031"
            | "/ws/2/recording/00000000-0000-4000-8000-000000000032"
            | "/ws/2/recording/00000000-0000-4000-8000-000000000033"
            | "/ws/2/recording/00000000-0000-4000-8000-000000000035"
            | "/ws/2/recording/00000000-0000-4000-8000-000000000036" => {
                let id = url.path().trim_start_matches("/ws/2/recording/");
                let (title, length, isrcs): (&str, u64, Vec<&str>) = match &id[id.len() - 2..] {
                    "31" => ("Chain", 200000, vec!["ZZCHN2600001"]),
                    "32" => ("Chain", 200500, vec!["ZZCHN2600001", "ZZCHN2600002"]),
                    "33" => ("Chain", 201000, vec!["ZZCHN2600002"]),
                    "35" => ("Fifth", 180000, vec!["ZZCHN2600003"]),
                    _ => ("Fifth", 180900, vec!["ZZNON2600001", "ZZNON2600002", "ZZNON2600003", "ZZNON2600004", "ZZCHN2600003"]),
                };
                (
                    200,
                    serde_json::to_vec(&serde_json::json!({
                        "id": id, "title": title, "length": length, "isrcs": isrcs,
                        "artist-credit": [{"name": "Someone", "joinphrase": "", "artist": {"id": "00000000-0000-4000-8000-0000000000a1", "name": "Someone"}}],
                        "relations": [],
                    }))
                    .unwrap(),
                )
            }
            // Any other ISRC of a recording read here (a duplicates check): MusicBrainz knows no
            // recording with it.
            "/ws/2/isrc/ZZCAP2600001" => (
                200,
                serde_json::to_vec(&serde_json::json!({"isrc": "ZZCAP2600001", "recordings": [
                    {"id": "00000000-0000-4000-8000-000000000071", "length": 210000, "title": "Capped"},
                    {"id": BIG_RECORDING, "length": 210000, "title": "Capped"}
                ]}))
                .unwrap(),
            ),
            path if synthetic(path).is_some() => synthetic(path).unwrap(),
            path if path.starts_with("/ws/2/isrc/") => (404, fixture("mb-isrc-GBUM72103841.json")),
            "/ws/2/recording/00000000-0000-4000-8000-000000000021"
            | "/ws/2/recording/00000000-0000-4000-8000-000000000022"
            | "/ws/2/recording/00000000-0000-4000-8000-000000000023"
            | "/ws/2/recording/00000000-0000-4000-8000-000000000024" => {
                let id = url.path().trim_start_matches("/ws/2/recording/");
                let (artist, length) = match &id[id.len() - 2..] {
                    "21" => ("00000000-0000-4000-8000-0000000000a1", 286000),
                    "22" => ("00000000-0000-4000-8000-0000000000a2", 286000),
                    "23" => ("00000000-0000-4000-8000-0000000000a1", 286000),
                    _ => ("00000000-0000-4000-8000-0000000000a1", 290500),
                };
                (
                    200,
                    serde_json::to_vec(&serde_json::json!({
                        "id": id,
                        "title": "Walking Disaster",
                        "length": length,
                        "isrcs": [if id.ends_with('1') || id.ends_with('2') { "ZZDIS2600001" } else { "ZZDIS2600002" }],
                        "artist-credit": [{"name": "Someone", "joinphrase": "", "artist": {"id": artist, "name": "Someone"}}],
                        "relations": [],
                    }))
                    .unwrap(),
                )
            }
            "/ws/2/release/19fc791d-01d1-460d-960a-edb19cad0ee8" => {
                (200, fixture("mb-release-19fc791d.json"))
            }
            "/ws/2/release/132919b9-60a8-4835-884f-3a943ba587bf" => {
                (200, fixture("mb-release-132919b9.json"))
            }
            "/ws/2/release/70477949-9da4-4fb3-ba60-268ff6f3a62c" => {
                (200, fixture("mb-release-70477949.json"))
            }
            // Any other release group's read (what an album link's genres are read from,
            // `music_sources::genre_facts`): not recorded here, as these tests are about keys.
            path if path.starts_with("/ws/2/release-group/") => (404, b"{}".to_vec()),
            "/lookup" if query("upc") == "0634904078164" => (200, fixture("itunes-upc.json")),
            "/lookup" if query("id") == "1097861770" => (200, fixture("itunes-song-1097861770.json")),
            "/lookup" if query("upc") == "0602557656527" => {
                (200, fixture("itunes-upc-0602557656527.json"))
            }
            "/lookup" => (200, fixture("itunes-upc-many.json")),
            // Deezer's API: its own records, and its lookups by ISRC and barcode.
            path if url.host_str() == Some("api.deezer.com") => (200, common::deezer_answer(path)),
            // A Wikipedia's own API: the article's Wikidata item.
            "/w/api.php" if url.host_str() != Some("www.wikidata.org") => {
                match (url.host_str().unwrap_or(""), query("titles").as_str()) {
                    ("en.wikipedia.org", "Kant") => (200, fixture("enwiki-kant-redirect.json")),
                    ("en.wikipedia.org", "OK_Computer") => (200, fixture("enwiki-ok-computer.json")),
                    // An article whose item is over Wikidata's cap.
                    ("en.wikipedia.org", "Big_Country") => (
                        200,
                        br#"{"query":{"pages":{"2":{"pageid":2,"ns":0,"title":"Big Country","pageprops":{"wikibase_item":"Q999999999"}}}}}"#.to_vec(),
                    ),
                    ("de.wikipedia.org", "Immanuel_Kant") => (
                        200,
                        br#"{"query":{"pages":{"1":{"pageid":1,"ns":0,"title":"Immanuel Kant","pageprops":{"wikibase_item":"Q9312"}}}}}"#.to_vec(),
                    ),
                    _ => (200, fixture("enwiki-missing.json")),
                }
            }
            // Walking Disaster's Wikidata item, found by its TIDAL ID, names the duplicate that
            // does not stand for the two (6a5c430a).
            "/w/api.php" if query("list") == "search" && query("srsearch").ends_with("P4578=3524506") => (
                200,
                br#"{"batchcomplete":"","query":{"searchinfo":{"totalhits":1},"search":[{"ns":0,"title":"Q77000001","pageid":77000001}]}}"#.to_vec(),
            ),
            // A track's Wikidata item names a recording whose record is over MusicBrainz's cap.
            "/w/api.php" if query("list") == "search" && query("srsearch").ends_with("P4578=1000072") => (
                200,
                br#"{"batchcomplete":"","query":{"searchinfo":{"totalhits":1},"search":[{"ns":0,"title":"Q77000002","pageid":77000002}]}}"#.to_vec(),
            ),
            "/w/api.php" if query("action") == "wbgetentities" && query("ids") == "Q77000002" => (
                200,
                serde_json::to_vec(&serde_json::json!({"entities": {"Q77000002": {"type": "item", "id": "Q77000002", "claims": {
                    "P4404": [{"mainsnak": {"snaktype": "value", "property": "P4404", "datavalue": {"value": BIG_RECORDING, "type": "string"}, "datatype": "external-id"}, "type": "statement", "rank": "normal"}],
                    "P4578": [{"mainsnak": {"snaktype": "value", "property": "P4578", "datavalue": {"value": "1000072", "type": "string"}, "datatype": "external-id"}, "type": "statement", "rank": "normal"}]
                }, "sitelinks": {}}}}))
                .unwrap(),
            ),
            "/w/api.php" if query("action") == "wbgetentities" && query("ids") == "Q77000001" => (
                200,
                serde_json::to_vec(&serde_json::json!({"entities": {"Q77000001": {"type": "item", "id": "Q77000001", "claims": {
                    "P4404": [{"mainsnak": {"snaktype": "value", "property": "P4404", "datavalue": {"value": "6a5c430a-8035-4217-97ac-ffa395f55bf9", "type": "string"}, "datatype": "external-id"}, "type": "statement", "rank": "normal"}],
                    "P4578": [{"mainsnak": {"snaktype": "value", "property": "P4578", "datavalue": {"value": "3524506", "type": "string"}, "datatype": "external-id"}, "type": "statement", "rank": "normal"}]
                }, "sitelinks": {}}}}))
                .unwrap(),
            ),
            "/w/api.php" if query("list") == "search" => (200, fixture("wd-search-p436.json")),
            // An item over Wikidata's cap.
            "/w/api.php" if query("action") == "wbgetentities" && query("ids") == "Q999999999" => {
                return Err(pinakes_core::resolver::egress::BodyTooLarge {
                    cap: pinakes_core::hubs::DEFAULT_BODY_CAP,
                }
                .into())
            }
            "/w/api.php" if query("action") == "wbgetentities" && query("ids") == "Q9312" => {
                (200, fixture("wd-kant.json"))
            }
            "/w/api.php" if query("action") == "wbgetentities" => {
                (200, fixture("wd-entities.json"))
            }
            other => panic!("unexpected request {other}"),
        };
        // As the services answer: iTunes says its JSON is JavaScript.
        let content_type = if url.path() == "/lookup" {
            "text/javascript"
        } else {
            "application/json"
        };
        Ok(Fetched {
            retry_after_secs: 120,
            ..common::fetched(url.clone(), status, content_type.into(), body)
        })
    }
}
/// An artist whose MusicBrainz record is over the cap.
/// Recordings and ISRCs written in MusicBrainz's answer shape for the duplicate rules, by MBID
/// suffix: (title, length, artist suffix, ISRCs). A drifting chain (…41 200 s, …42 202.5 s, …43
/// 205 s: each step within 3 s, the ends 5 s apart); a stray ISRC (…51 and …52 agree on one, …52
/// shares another with …53 by another artist); a duration's pick with a duplicate (…62, picked
/// against …63 30 s longer, agrees with …61 on another ISRC); the window's edge (…81 and …82
/// are 3,000 ms apart, …83 and …84 3,001 ms).
const SYNTHETIC: &[(&str, &str, u64, &str, &[&str])] = &[
    ("41", "Drift", 200_000, "a1", &["ZZDRF2600001"]),
    (
        "42",
        "Drift",
        202_500,
        "a1",
        &["ZZDRF2600001", "ZZDRF2600002"],
    ),
    ("43", "Drift", 205_000, "a1", &["ZZDRF2600002"]),
    ("51", "Stray", 190_000, "a1", &["ZZSTR2600001"]),
    (
        "52",
        "Stray",
        190_500,
        "a1",
        &["ZZSTR2600001", "ZZSTR2600002"],
    ),
    ("53", "Stray", 190_500, "a2", &["ZZSTR2600002"]),
    ("61", "Picked", 200_500, "a1", &["ZZPCK2600002"]),
    (
        "62",
        "Picked",
        200_000,
        "a1",
        &["ZZPCK2600001", "ZZPCK2600002"],
    ),
    ("63", "Picked", 230_000, "a1", &["ZZPCK2600001"]),
    ("71", "Capped", 210_000, "a1", &["ZZCAP2600001"]),
    ("81", "Edge", 200_000, "a1", &["ZZEDG2600001"]),
    ("82", "Edge", 203_000, "a1", &["ZZEDG2600001"]),
    ("83", "Over", 200_000, "a1", &["ZZOVR2600001"]),
    ("84", "Over", 203_001, "a1", &["ZZOVR2600001"]),
];
fn synthetic(path: &str) -> Option<(u16, Vec<u8>)> {
    let mbid = |n: &str| format!("00000000-0000-4000-8000-0000000000{n}");
    if let Some(id) = path.strip_prefix("/ws/2/recording/") {
        let (n, title, length, artist, isrcs) = SYNTHETIC.iter().find(|(n, ..)| mbid(n) == id)?;
        // The duration's pick (…62) and …71 have a link of their own on MusicBrainz.
        let relations = if ["62", "71"].contains(n) {
            serde_json::json!([{"type": "free streaming", "target-type": "url", "ended": false,
                "url": {"resource": format!("https://www.deezer.com/track/{n}000{n}")}}])
        } else {
            serde_json::json!([])
        };
        return Some((
            200,
            serde_json::to_vec(&serde_json::json!({
                "id": mbid(n), "title": title, "length": length, "isrcs": isrcs, "video": false,
                "artist-credit": [{"name": "Someone", "joinphrase": "",
                    "artist": {"id": format!("00000000-0000-4000-8000-0000000000{artist}"), "name": "Someone"}}],
                "relations": relations,
            }))
            .unwrap(),
        ));
    }
    let isrc = path.strip_prefix("/ws/2/isrc/")?;
    let recordings: Vec<serde_json::Value> = SYNTHETIC
        .iter()
        .filter(|(.., isrcs)| isrcs.contains(&isrc))
        .map(|(n, title, length, ..)| serde_json::json!({"id": mbid(n), "title": title, "length": length}))
        .collect();
    (!recordings.is_empty()).then(|| {
        (
            200,
            serde_json::to_vec(&serde_json::json!({"isrc": isrc, "recordings": recordings}))
                .unwrap(),
        )
    })
}
const BIG_BAND: &str = "00000000-0000-4000-8000-00000000000b";
/// A recording whose record is over MusicBrainz's cap: its page keys nothing, as the read that
/// tells which recording stands for its duplicates could not be made.
const BIG_RECORDING: &str = "00000000-0000-4000-8000-00000000000c";
fn egress(transport: Arc<Recorded>) -> Egress {
    Egress::with_backends(
        common::unpaced_egress_config(),
        Arc::new(PublicDns),
        transport,
    )
}

#[tokio::test]
async fn musicbrainz_answers_known_unknown_and_busy() {
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let e = egress(t.clone());
    let track = musicbrainz::url(
        &e,
        musicbrainz::BASE,
        "https://open.spotify.com/track/6LgJvl0Xdtc73RJ1mmpotq",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        track.targets,
        [(
            MbKind::Recording,
            "9f9cf187-d6f9-437f-9d98-d59cdbd52757".into()
        )]
    );
    let recording = musicbrainz::entity(
        &e,
        musicbrainz::BASE,
        MbKind::Recording,
        &track.targets[0].1,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(recording.title.as_deref(), Some("Paranoid Android"));
    // A URL MusicBrainz does not know: nothing, not an error.
    assert!(musicbrainz::url(
        &e,
        musicbrainz::BASE,
        "https://open.spotify.com/track/unknown"
    )
    .await
    .unwrap()
    .is_none());
    // A busy hub: retry later, with the hub's own wait.
    let busy = musicbrainz::url(&e, musicbrainz::BASE, "https://busy.example/x")
        .await
        .unwrap_err();
    let retry = busy.downcast_ref::<RetryLater>().expect("retry later");
    assert_eq!((retry.class, retry.seconds), ("musicbrainz_busy", 120));
    // A rate limit (429) is a retry after the hub's own wait too: the egress answers every 429
    // so, under its own class, before the hub reads it.
    let limited = musicbrainz::url(&e, musicbrainz::BASE, "https://limited.example/x")
        .await
        .unwrap_err();
    let retry = limited.downcast_ref::<RetryLater>().expect("retry later");
    assert_eq!((retry.class, retry.seconds), ("http_4xx", 120));
    // A malformed MBID asks nothing.
    let before = t.seen.lock().unwrap().len();
    assert!(
        musicbrainz::entity(&e, musicbrainz::BASE, MbKind::Release, "not-an-mbid")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(t.seen.lock().unwrap().len(), before);
}

#[tokio::test]
async fn wikidata_reads_back_every_hit_before_choosing_one() {
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let e = egress(t.clone());
    // Two items carry this release group: ambiguous, no item.
    let found = wikidata::item_with(&e, "P436", "b1392450-e666-3926-a536-22c65f834433")
        .await
        .unwrap();
    assert_eq!(found, wikidata::Found::Ambiguous(2));
    let seen = t.seen.lock().unwrap().clone();
    assert!(
        seen[0].contains("srsearch=haswbstatement%3AP436%3Db1392450-e666-3926-a536-22c65f834433"),
        "{seen:?}"
    );
    assert!(seen[1].contains("ids=Q202996%7CQ33328630"), "{seen:?}");
    // Spotify album ID of one of them: exactly that item, with its sitelinks.
    let found = wikidata::item_with(&e, "P2205", "2fGCAYUMssLKiUAoNdxGLx")
        .await
        .unwrap();
    let wikidata::Found::One(item) = found else {
        panic!("{found:?}")
    };
    assert_eq!(item.qid, "Q202996");
    assert!(item.sitelinks.contains_key("dewiki"));
    // A value the search syntax cannot carry exactly asks nothing.
    let before = t.seen.lock().unwrap().len();
    assert_eq!(
        wikidata::item_with(&e, "P436", "a value with spaces")
            .await
            .unwrap(),
        wikidata::Found::None
    );
    assert_eq!(t.seen.lock().unwrap().len(), before);
}

/// Deezer's API is never called while its source is switched off, whatever path asks, and
/// switching it off hides nothing of deezer.com: a tagged Deezer album
/// resolves from its own page, the album's other editions list it from MusicBrainz and
/// Wikidata (P2723) and join it, and search finds it. Deezer itself records nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn deezer_s_api_stays_off_and_its_links_stay(pool: sqlx::PgPool) {
    use tower::ServiceExt;
    if !needs_also_on(&["musicbrainz", "wikidata"]) {
        return;
    }
    // The default configuration (stated here: nothing of the process environment is read) with
    // Deezer switched off, and the egress rule the daemon derives from it
    // (`also_on::off_hosts`).
    let mut config = Config::default();
    if has_also_on(&["deezer"]) {
        config.also_on.sources.insert(
            "deezer".into(),
            also_on::SourceOptions {
                enabled: Some(false),
                ..Default::default()
            },
        );
        config.egress.off_hosts = also_on::off_hosts(&config);
    }
    if has_also_on(&["deezer"]) {
        let deezer = also_on::registered()
            .iter()
            .find(|s| s.id() == "deezer")
            .unwrap();
        assert!(!config.also_on.source_on(deezer.as_ref()), "switched off");
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let guarded = Egress::with_backends(config.egress.clone(), Arc::new(PublicDns), t.clone());
    // A tagged deezer.com link resolves from its page, typed by its Open Graph type.
    let deezer = "https://www.deezer.com/album/14879699";
    assert_eq!(
        pinakes_core::resolver::classify_config(deezer, &config),
        Some("web")
    );
    let web = pinakes_core::resolver::web::WebResolver {
        oembed_policy: pinakes_core::resolver::cards::OembedPolicy::Always,
        cards: None,
        events: None,
        egress: guarded.clone(),
        config: config.web.clone(),
    };
    let page = web
        .resolve_with_policy(deezer, Default::default())
        .await
        .unwrap();
    assert_eq!(page.type_name, "MusicAlbum", "{page:?}");
    assert_eq!(page.name.as_deref(), Some("OK Computer"));
    // Two Spotify editions: MusicBrainz names Deezer's album for the first, Wikidata (P2723)
    // for the second.
    let first = "https://open.spotify.com/album/6dVIqQ8qmQ5GBnJ9shOYGE";
    let second = "https://open.spotify.com/album/2fGCAYUMssLKiUAoNdxGLx";
    let mut ids = vec![];
    for (uri, doc) in [
        (deezer, page),
        (first, ResourceMeta::new(first, "media", 86400)),
        (second, ResourceMeta::new(second, "media", 86400)),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = doc;
        d.set_type("MusicAlbum");
        d.name.get_or_insert_with(|| "OK Computer".into());
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) SELECT id,repeat('a',52),'tag','/pub/test/tags/'||id,'music',now() FROM unnest($1::text[]) id")
        .bind(&ids)
        .execute(&pool)
        .await
        .unwrap();
    let cx = also_on::Context {
        egress: guarded.clone(),
        config: Arc::new(config.clone()),
    };
    sqlx::query("INSERT INTO also_on_dirty(resource_id) SELECT id FROM resource ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    // Not one request to Deezer's API, by any path; its pages are read as any site's.
    let seen = t.seen.lock().unwrap().clone();
    assert!(
        !seen.iter().any(|s| s.contains("api.deezer.com")),
        "{seen:?}"
    );
    assert!(seen.contains(&"www.deezer.com/album/14879699".to_owned()));
    // Nor at the egress itself: a request there is refused before it is made, while the source
    // that names the host as its API's is in the build and off.
    if has_also_on(&["deezer"]) {
        assert!(guarded
            .discover(
                "https://api.deezer.com/album/14879699",
                &FetchOptions {
                    accept: Some("application/json".into()),
                    ..Default::default()
                },
                60
            )
            .await
            .is_err());
        assert_eq!(t.seen.lock().unwrap().len(), seen.len());
    }
    // Deezer records nothing: no key, link, fact or stream.
    let deezer_rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM resource_key WHERE source='deezer' OR via='deezer')+(SELECT count(*) FROM derived_link WHERE source='deezer' OR via='deezer')+(SELECT count(*) FROM resource_fact WHERE source='deezer')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(deezer_rows, 0);
    let app = api::router(AppState::new(pool.clone(), config).unwrap());
    let get = |path: String| {
        let app = app.clone();
        async move {
            let mut request = axum::http::Request::builder()
                .uri(path)
                .body(axum::body::Body::empty())
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
            ));
            let response = app.oneshot(request).await.unwrap();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }
    };
    // Each edition lists the Deezer album: the tagged card, joined to it.
    for id in &ids[1..] {
        let card = get(format!("/v1/resources/{id}")).await;
        let also_on = card["also_on"].as_array().unwrap();
        assert!(
            also_on
                .iter()
                .any(|e| e["uri"] == deezer && e["id"] == ids[0].as_str()),
            "{card}"
        );
    }
    let card = get(format!("/v1/resources/{}", ids[0])).await;
    assert_eq!(card["name"], "OK Computer", "{card}");
    // Search finds it, by its site too.
    let found = get("/v1/search?host=www.deezer.com".into()).await;
    let items: Vec<&str> = found["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(items, [ids[0].as_str()], "{found}");
}

/// The Deezer source asked directly, past the worker's switch and through an egress without the
/// off-hosts rule, still calls nothing while it is off: its own record of a Deezer link, or a
/// lookup by ISRC. On, the same lookups ask Deezer's API.
#[tokio::test]
async fn the_deezer_source_off_calls_nothing_even_asked_directly() {
    if !needs_also_on(&["deezer"]) {
        return;
    }
    let deezer = also_on::registered()
        .iter()
        .find(|s| s.id() == "deezer")
        .unwrap();
    let subjects = [
        ("https://www.deezer.com/album/41839661", vec![]),
        (
            "https://tidal.com/track/534050211",
            vec![("isrc:GBUM71029604".to_owned(), "tidal".to_owned())],
        ),
    ];
    for on in [false, true] {
        let mut config = Config::default();
        config.also_on.sources.insert(
            "deezer".into(),
            also_on::SourceOptions {
                enabled: Some(on),
                ..Default::default()
            },
        );
        let t = Arc::new(Recorded {
            seen: Mutex::default(),
        });
        let cx = also_on::Context {
            egress: egress(t.clone()),
            config: Arc::new(config),
        };
        for (uri, keys) in &subjects {
            let subject = also_on::Subject {
                id: "r1".into(),
                uri: (*uri).into(),
                status: "ok".into(),
                type_name: None,
                doc: None,
                keys: keys.clone(),
                first_seen_at: None,
                candidates: vec![],
            };
            assert!(deezer.applies(&subject), "{uri}");
            let found = deezer.lookup(&cx, &subject).await;
            assert_eq!(found.is_ok(), on, "{uri}: {found:?}");
        }
        let seen = t.seen.lock().unwrap().clone();
        assert_eq!(
            seen.iter().any(|s| s.starts_with("api.deezer.com")),
            on,
            "{seen:?}"
        );
    }
}

/// Two Spotify editions of one album: MusicBrainz names the first (a release, its links and,
/// through its barcode, the Apple Music album), Wikidata the second (its item and release
/// group). The shared release group joins them: one group of two, and each card lists the
/// derived links of both by service (never the other edition itself, a page of its own service).
#[sqlx::test(migrations = "../../migrations")]
async fn music_links_join_through_the_hubs_and_list_each_others_links(pool: sqlx::PgPool) {
    common::nothing_is_a_preview(&pool).await;
    use tower::ServiceExt;
    if !needs_also_on(&["musicbrainz", "wikidata"]) {
        return;
    }
    let first = "https://open.spotify.com/album/6dVIqQ8qmQ5GBnJ9shOYGE";
    let second = "https://open.spotify.com/album/2fGCAYUMssLKiUAoNdxGLx";
    let mut ids = vec![];
    for (uri, name) in [(first, "OK Computer"), (second, "OK Computer OKNOTOK")] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "media", 86400);
        d.set_type("MusicAlbum");
        d.name = Some(name.into());
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let config = Config::default();
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(config.clone()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let keys = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT key||' '||source FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\"",
            )
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        keys(ids[0].clone()).await,
        [
            "mb:release-group:b1392450-e666-3926-a536-22c65f834433 musicbrainz",
            "mb:release:30702389-5c67-4438-9ea0-2351c8de0f1d musicbrainz",
            "upc:0634904078164 musicbrainz"
        ]
    );
    // The first album's Spotify ID is not the one Wikidata records: no item, no key.
    assert_eq!(
        keys(ids[1].clone()).await,
        [
            "mb:release-group:b1392450-e666-3926-a536-22c65f834433 wikidata",
            "wikidata:Q202996 wikidata"
        ]
    );
    common::drain_groups(&pool, &Default::default()).await;
    // The release group both carry is one group of the two.
    let mut groups = vec![];
    for id in &ids {
        let group: Option<String> =
            sqlx::query_scalar("SELECT group_id FROM group_unit WHERE resource_id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        groups.push(group.expect("the edition is in a group"));
    }
    assert_eq!(groups[0], groups[1]);
    let app = api::router(AppState::new(pool.clone(), config).unwrap());
    let read = |id: String| {
        let app = app.clone();
        async move {
            let mut request = axum::http::Request::builder()
                .uri(format!("/v1/resources/{id}"))
                .body(axum::body::Body::empty())
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
            ));
            let response = app.oneshot(request).await.unwrap();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        }
    };
    let card = read(ids[0].clone()).await;
    let other = read(ids[1].clone()).await;
    for c in [&card, &other] {
        assert_eq!(
            c["group"],
            serde_json::json!({"id": groups[0], "size": 2}),
            "{c}"
        );
    }
    // One link per service, as every card shows: the other edition is a page of the card's own
    // service (Spotify), so it does not show.
    let also_on = card["also_on"].as_array().unwrap();
    assert!(also_on.iter().all(|e| e["id"] != ids[1].as_str()), "{card}");
    // The second edition's card lists what the first's hub found (the Bandcamp album is a link
    // of the first's MusicBrainz release; the second's Wikidata item names none), and the first
    // edition itself stays out.
    let listed = other["also_on"].as_array().unwrap();
    assert!(listed.iter().all(|e| e["id"] != ids[0].as_str()), "{other}");
    assert!(
        listed.iter().any(
            |e| e["uri"] == "https://radiohead.bandcamp.com/album/ok-computer"
                && e["derived"] == true
        ),
        "{other}"
    );
    let derived: Vec<(&str, &str, &str)> = also_on
        .iter()
        .map(|e| {
            assert_eq!(e["derived"], true);
            (
                e["site"].as_str().unwrap(),
                e["uri"].as_str().unwrap(),
                e["via"].as_str().unwrap(),
            )
        })
        .collect();
    // Both editions' derived links, each URL once (the same Apple album came through
    // iTunes for the first, in the US storefront, and through Wikidata for the second: one
    // link, as the storefront is no part of it).
    for expected in [
        ("Apple Music", "https://music.apple.com/album/1097861387"),
        (
            "Bandcamp",
            "https://radiohead.bandcamp.com/album/ok-computer",
        ),
        ("Deezer", "https://www.deezer.com/album/14879699"),
        ("TIDAL", "https://tidal.com/album/58990510"),
    ] {
        assert!(
            derived
                .iter()
                .any(|(site, uri, _)| (*site, *uri) == expected),
            "{expected:?} in {derived:?}"
        );
    }
    let uris: Vec<&str> = derived.iter().map(|d| d.1).collect();
    let mut once = uris.clone();
    once.dedup();
    assert_eq!(uris.len(), once.len());
    // iTunes answers the barcode MusicBrainz named with the one album MusicBrainz itself
    // relates to the release: one link, kept by the source that found it first (`musicbrainz`,
    // keyed by the release), and iTunes was asked (by its own source, when the build has it).
    let apple: Vec<String> = sqlx::query_scalar(
        "SELECT via||' '||key FROM derived_link WHERE resource_id=$1 AND uri='https://music.apple.com/album/1097861387'",
    )
    .bind(&ids[0])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        apple,
        ["musicbrainz mb:release:30702389-5c67-4438-9ea0-2351c8de0f1d"]
    );
    if has_also_on(&["itunes"]) {
        assert!(
            t.seen
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("/lookup?upc=0634904078164")),
            "{:?}",
            t.seen.lock().unwrap()
        );
    }
    // Album level only: no track, no artist, and never a non-music page.
    for (_, uri, _) in &derived {
        let link = pinakes_core::music::parse(uri).unwrap();
        assert!(
            matches!(
                link.level,
                pinakes_core::music::Level::Album | pinakes_core::music::Level::Playlist
            ),
            "{uri}"
        );
    }
    // By service name, then URL.
    let sites: Vec<String> = derived.iter().map(|d| d.0.to_lowercase()).collect();
    let mut sorted = sites.clone();
    sorted.sort();
    assert_eq!(sites, sorted);
}

/// An English link (a redirect's title) and a German article are one Wikidata item: they join,
/// and each card lists the other first, then the other editions and encyclopedias.
#[sqlx::test(migrations = "../../migrations")]
async fn wikipedia_editions_join_through_their_item(pool: sqlx::PgPool) {
    use tower::ServiceExt;
    // The articles' cards are the wikipedia source's.
    if !needs_also_on(&["wikipedia"]) {
        return;
    }
    let en = "https://en.m.wikipedia.org/wiki/Kant";
    let de = "https://de.wikipedia.org/wiki/Immanuel_Kant";
    let mut ids = vec![];
    for uri in [en, de] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "web", 86400);
        d.set_type("Article");
        d.name = Some("Immanuel Kant".into());
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    // The mobile link is an alias of the canonical article.
    let root: String = sqlx::query_scalar("SELECT root_id FROM resource_alias WHERE alias_id=$1")
        .bind(&ids[0])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        root,
        pinakes_core::model::identity("https://en.wikipedia.org/wiki/Kant")
            .unwrap()
            .0
    );
    let config = Config::default();
    let cx = also_on::Context {
        egress: egress(Arc::new(Recorded {
            seen: Mutex::default(),
        })),
        config: Arc::new(config.clone()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    common::nothing_is_a_preview(&pool).await;
    let app = api::router(AppState::new(pool.clone(), config).unwrap());
    let mut request = axum::http::Request::builder()
        .uri(format!("/v1/resources/{}", ids[1]))
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let card: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let also_on = card["also_on"].as_array().unwrap();
    assert_eq!(also_on[0]["id"], root.as_str(), "{card}");
    let sites: Vec<&str> = also_on[1..]
        .iter()
        .map(|e| e["site"].as_str().unwrap())
        .collect();
    for site in [
        "Britannica",
        "Stanford Encyclopedia of Philosophy",
        "Wikipedia (fr)",
    ] {
        assert!(sites.contains(&site), "{site} in {sites:?}");
    }
    // Never its own edition. The tagged English link is a redirect's title; the English
    // edition the item names is the article itself, another URL, so it is listed too.
    assert!(!sites.contains(&"Wikipedia (de)"));
    assert!(also_on[1..]
        .iter()
        .any(|e| e["uri"] == "https://en.wikipedia.org/wiki/Immanuel_Kant"));
    // The two editions' runs name each other's resources (keyed links) at once, and neither
    // fails: each locks the rows it touches in order.
    let failed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM also_on_dirty WHERE last_error IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(failed, 0);
}

/// A Wikidata item link is its own hub: any spelling is the item's canonical link, and its card
/// lists the item's encyclopedia entries and Wikipedia editions from its own claims and
/// sitelinks (one request, no search).
#[sqlx::test(migrations = "../../migrations")]
async fn a_wikidata_item_lists_its_editions_and_encyclopedias(pool: sqlx::PgPool) {
    use tower::ServiceExt;
    // The item's card is the wikidata_item source's.
    if !needs_also_on(&["wikidata_item"]) {
        return;
    }
    let spelled = "https://m.wikidata.org/wiki/Q9312";
    let alias = store::ensure_resource(&pool, spelled).await.unwrap();
    let id = pinakes_core::model::identity("https://www.wikidata.org/wiki/Q9312")
        .unwrap()
        .0;
    let root: String = sqlx::query_scalar("SELECT root_id FROM resource_alias WHERE alias_id=$1")
        .bind(&alias)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(root, id);
    let mut d = ResourceMeta::new(
        "https://www.wikidata.org/wiki/Q9312",
        "event_platform",
        86400,
    );
    d.set_type("Person");
    d.name = Some("Immanuel Kant".into());
    store::save_document(&pool, &id, 0, &d).await.unwrap();
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let config = Config::default();
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(config.clone()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let seen = t.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "one request: {seen:?}");
    assert!(seen[0].contains("action=wbgetentities") && seen[0].contains("ids=Q9312"));
    let app = api::router(AppState::new(pool.clone(), config).unwrap());
    let mut request = axum::http::Request::builder()
        .uri(format!("/v1/resources/{id}"))
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let card: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let sites: Vec<&str> = card["also_on"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["site"].as_str().unwrap())
        .collect();
    for site in [
        "Britannica",
        "Stanford Encyclopedia of Philosophy",
        "Wikipedia (en)",
        "Wikipedia (de)",
    ] {
        assert!(sites.contains(&site), "{site} in {sites:?}");
    }
    let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM resource_key WHERE resource_id=$1")
        .bind(&id)
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(keys, ["wikidata:Q9312"]);
}

/// An album link MusicBrainz relates to several releases of one release group (Dracula: TIDAL,
/// Apple and Deezer each point to "Dracula" and "Dracula (remix)") takes the release group's key
/// alone, and the links every release has. A configured mirror is asked instead of musicbrainz.org.
#[sqlx::test(migrations = "../../migrations")]
async fn editions_of_one_release_group_take_the_group(pool: sqlx::PgPool) {
    if !needs_also_on(&["musicbrainz"]) {
        return;
    }
    let uri = "https://tidal.com/album/495402659";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    let mut d = ResourceMeta::new(uri, "media", 86400);
    d.set_type("MusicAlbum");
    store::save_document(&pool, &id, 0, &d).await.unwrap();
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let mut config = Config::default();
    config.also_on.sources.insert(
        "musicbrainz".into(),
        also_on::SourceOptions {
            base_url: Some("https://mb-mirror.example/ws/2".into()),
            ..Default::default()
        },
    );
    config.validate().unwrap();
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(config),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let rows = |sql: &'static str| {
        let (pool, id) = (pool.clone(), id.clone());
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        rows("SELECT key FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\"").await,
        [
            "mb:release-group:86b6aeeb-f305-45f6-a9c0-76bd6235227e",
            "upc:0196874054246"
        ]
    );
    assert_eq!(
        rows("SELECT site||' '||uri FROM derived_link WHERE resource_id=$1 AND source='musicbrainz' ORDER BY site COLLATE \"C\"").await,
        [
            "Apple Music https://music.apple.com/album/1874125260",
            "Deezer https://www.deezer.com/album/910510411",
            "Qobuz https://open.qobuz.com/album/l048fnzy555c8",
            "Spotify https://open.spotify.com/album/6KFq3hJB6JnNvDbEHRvPoK",
        ]
    );
    // Facts both releases share: the barcode, not either MBID or the differing credits.
    assert_eq!(
        rows("SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 AND source<>'editions' ORDER BY name COLLATE \"C\"").await,
        ["upc 0196874054246"]
    );
    let seen = t.seen.lock().unwrap().clone();
    // The lookups and the release group's read for the album's genres (`editions` then browses
    // the release group's releases).
    let mb: Vec<_> = seen
        .iter()
        .filter(|s| s.contains("/ws/2/") && !s.contains("/ws/2/release?"))
        .collect();
    assert_eq!(mb.len(), 4, "{seen:?}");
    assert!(
        mb.iter()
            .any(|s| s.contains("/ws/2/release-group/86b6aeeb-f305-45f6-a9c0-76bd6235227e")),
        "{seen:?}"
    );
    assert!(
        mb.iter().all(|s| s.starts_with("mb-mirror.example/ws/2/")),
        "{seen:?}"
    );
}

/// Bohemian Rhapsody on TIDAL: a TIDAL track page states its own ISRC, a key. One
/// MusicBrainz does not relate by URL joins the one recording its ISRC is on; an ISRC nobody else
/// knows keeps its key and stays alone; one MusicBrainz gives to two recordings is no key.
#[sqlx::test(migrations = "../../migrations")]
async fn a_service_pages_own_isrc_joins_its_recording(pool: sqlx::PgPool) {
    common::nothing_is_a_preview(&pool).await;
    if !needs_also_on(&["service", "musicbrainz"]) {
        return;
    }
    let tracks = [
        // The seed: MusicBrainz relates the URL to recording b1a9c0e9.
        (
            "https://tidal.com/track/567396540",
            "GBCEE0100112",
            "Greatest Hits - We Will Rock You Edition",
        ),
        // Not related by URL; its ISRC is on b1a9c0e9 alone.
        (
            "https://tidal.com/track/534050211",
            "GBUM71029604",
            "A Night At The Opera (Deluxe Edition)",
        ),
        // An ISRC MusicBrainz does not know.
        (
            "https://tidal.com/track/551040646",
            "GBUM72103841",
            "Greatest Hits",
        ),
    ];
    let mut ids = vec![];
    for (uri, isrc, album) in tracks {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicRecording");
        d.name = Some("Bohemian Rhapsody".into());
        d.attributes.insert("isrc".into(), isrc.into());
        // As TIDAL's JSON-LD states them.
        d.attributes.insert("artist".into(), "Queen".into());
        d.attributes.insert("album".into(), album.into());
        d.attributes.insert("duration".into(), "PT5M55S".into());
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    // A tagged Spotify track MusicBrainz names only on the recording (its own URL lookup knows
    // nothing): the derived link's key joins it.
    let spotify = "https://open.spotify.com/track/2OBofMJx94NryV2SK8p8Zf";
    let spotify_id = store::ensure_resource(&pool, spotify).await.unwrap();
    let mut d = ResourceMeta::new(spotify, "jsonld", 86400);
    d.set_type("MusicRecording");
    store::save_document(&pool, &spotify_id, 0, &d)
        .await
        .unwrap();
    // Another host's isrcCode is a fact at most, never a key.
    let other = "https://example.org/bohemian-rhapsody";
    let other_id = store::ensure_resource(&pool, other).await.unwrap();
    let mut d = ResourceMeta::new(other, "jsonld", 86400);
    d.attributes.insert("isrc".into(), "GBUM71029604".into());
    store::save_document(&pool, &other_id, 0, &d).await.unwrap();
    // So is a music service's whose uploaders type the ISRC (Bandcamp, SoundCloud).
    let uploaded = "https://someone.bandcamp.com/track/bohemian-rhapsody";
    let uploaded_id = store::ensure_resource(&pool, uploaded).await.unwrap();
    let mut d = ResourceMeta::new(uploaded, "jsonld", 86400);
    d.set_type("MusicRecording");
    d.attributes.insert("isrc".into(), "GBUM71029604".into());
    store::save_document(&pool, &uploaded_id, 0, &d)
        .await
        .unwrap();
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let keys = "SELECT key||' '||source||' '||via FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\",source";
    let joined = rows(keys, ids[1].clone()).await;
    assert!(
        joined.contains(&"isrc:GBUM71029604 service tidal".to_owned()),
        "{joined:?}"
    );
    assert!(
        joined.contains(
            &"mb:recording:b1a9c0e9-d987-4042-ae91-78d6a3267d69 musicbrainz musicbrainz".to_owned()
        ),
        "{joined:?}"
    );
    assert_eq!(
        rows(keys, ids[2].clone()).await,
        ["isrc:GBUM72103841 service tidal"]
    );
    assert!(rows(keys, other_id).await.is_empty());
    assert!(rows(keys, uploaded_id.clone()).await.is_empty());
    assert_eq!(
        rows(
            "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1",
            uploaded_id.clone()
        )
        .await,
        ["isrc GBUM71029604"]
    );
    assert_eq!(
        rows(
            "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 AND source='service' ORDER BY name COLLATE \"C\"",
            ids[1].clone()
        )
        .await,
        [
            "album A Night At The Opera (Deluxe Edition)",
            "artist Queen",
            "duration 355",
            "isrc GBUM71029604"
        ]
    );
    let group = "SELECT coalesce(group_id,'-') FROM group_unit WHERE resource_id=$1";
    let seed = rows(group, ids[0].clone()).await;
    assert_ne!(seed, ["-"]);
    assert_eq!(rows(group, ids[1].clone()).await, seed);
    assert_eq!(rows(group, ids[2].clone()).await, ["-"]);
    assert_eq!(rows(group, spotify_id.clone()).await, seed);
    assert_eq!(rows(group, uploaded_id).await, ["-"]);
    assert_eq!(
        rows(
            "SELECT value FROM resource_fact WHERE resource_id=$1 AND name='original_album'",
            ids[0].clone()
        )
        .await,
        ["A Night at the Opera"]
    );
    // Both TIDAL links are tagged: a card shows the one on the original album.
    let card: serde_json::Value = sqlx::query_scalar("SELECT also_on($1,$1,8,true)")
        .bind(&spotify_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let tidal: Vec<&str> = card
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["uri"].as_str().unwrap().starts_with("https://tidal.com/"))
        .map(|e| e["uri"].as_str().unwrap())
        .collect();
    assert_eq!(tidal, ["https://tidal.com/track/534050211"], "{card}");
    // The recording's other links, found through the ISRC.
    let links = rows(
        "SELECT uri FROM derived_link WHERE resource_id=$1 ORDER BY uri COLLATE \"C\"",
        ids[1].clone(),
    )
    .await;
    assert!(
        links.contains(&"https://www.deezer.com/track/4329888262".to_owned()),
        "{links:?}"
    );
    let seen = t.seen.lock().unwrap().clone();
    // The five music links' URL lookups: one batched request, then each from the cache (the
    // unknown links' 404s too).
    let lookups: Vec<&String> = seen.iter().filter(|s| s.contains("/ws/2/url?")).collect();
    assert_eq!(lookups.len(), 1, "{lookups:?}");
    assert_eq!(lookups[0].matches("resource=").count(), 5, "{lookups:?}");
    assert!(
        seen.iter().any(|s| s.contains("/ws/2/isrc/GBUM71029604")),
        "{seen:?}"
    );
    // The seed's ISRC is on two recordings that agree (the album version and its remaster, 1.5 s
    // apart): one recording, so the ISRC is its key and so is the remaster's MBID, beside the
    // recording its own URL relation names.
    assert!(
        seen.iter().any(|s| s.contains("/ws/2/isrc/GBCEE0100112")),
        "{seen:?}"
    );
    let seed_keys = rows(keys, ids[0].clone()).await;
    for key in [
        "isrc:GBCEE0100112 service tidal",
        "mb:recording:b1a9c0e9-d987-4042-ae91-78d6a3267d69 service tidal",
    ] {
        assert!(seed_keys.contains(&key.to_owned()), "{key}: {seed_keys:?}");
    }
    assert!(
        !seed_keys.iter().any(|k| k.contains("dc2f9b64")),
        "{seed_keys:?}"
    );
}

/// An ISRC MusicBrainz gives to several recordings that agree (the same artists, the same title
/// once the identity-keeping tags go, lengths within 3 s or unknown) names one recording not
/// yet merged: the ISRC and every MBID are the track's keys, from its own page (`service`), from
/// `musicbrainz` (a URL MusicBrainz does not relate, with the union of the recordings' links and
/// facts) and from the ISRC's own MusicBrainz page (`musicbrainz_entity`), so the track, the
/// recordings' pages and the ISRC page are one group. Recordings that disagree (another artist;
/// 4.5 s apart) keep today's rule: the duration picks one or the ISRC stays a fact.
#[sqlx::test(migrations = "../../migrations")]
async fn duplicate_recordings_of_one_isrc_are_one_recording(pool: sqlx::PgPool) {
    if !needs_also_on(&["service", "musicbrainz", "musicbrainz_entity"]) {
        return;
    }
    let first = "4da0e503-0cef-4dd7-a5b7-b08bea3db145";
    let second = "6a5c430a-8035-4217-97ac-ffa395f55bf9";
    let tidal = "https://tidal.com/track/3524506";
    let pages = [
        format!("https://musicbrainz.org/recording/{first}"),
        format!("https://musicbrainz.org/recording/{second}"),
        "https://musicbrainz.org/isrc/USUM70740306".to_owned(),
    ];
    let other_artist = "https://tidal.com/track/1000001";
    let far_apart = "https://tidal.com/track/1000002";
    let mut ids = std::collections::BTreeMap::new();
    for (uri, isrc) in [
        (tidal, Some("USUM70740306")),
        (other_artist, Some("ZZDIS2600001")),
        (far_apart, Some("ZZDIS2600002")),
        (pages[0].as_str(), None),
        (pages[1].as_str(), None),
        (pages[2].as_str(), None),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicRecording");
        if let Some(isrc) = isrc {
            // As TIDAL's JSON-LD states them.
            d.name = Some("Walking Disaster".into());
            d.attributes.insert("isrc".into(), isrc.into());
            d.attributes.insert("artist".into(), "Sum 41".into());
            d.attributes.insert("duration".into(), "PT4M46S".into());
        }
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.insert(uri.to_owned(), id);
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let keys = "SELECT key||' '||source||' '||via FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\",source";
    // A key is stored once per resource, under the first source that vouched for it: the page's
    // own ISRC (`service`, via TIDAL) keys the ISRC and both recordings before `musicbrainz`.
    let track = rows(keys, ids[tidal].clone()).await;
    for key in [
        "isrc:USUM70740306 service tidal".to_owned(),
        format!("mb:recording:{first} service tidal"),
    ] {
        assert!(track.contains(&key), "{key}: {track:?}");
    }
    // The recording that stands for the duplicates is the one with the smaller MBID; the other's
    // MBID is a fact, never a key (a group holds one recording MBID).
    assert!(
        !track.iter().any(|k| k.contains(second)),
        "{second}: {track:?}"
    );
    // The union of the recordings' facts, each once.
    let facts = rows(
        "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 ORDER BY name COLLATE \"C\",value COLLATE \"C\"",
        ids[tidal].clone(),
    )
    .await;
    for fact in [
        "artist Sum 41",
        "isrc USUM70740306",
        &format!("mbid {first}"),
        &format!("mbid_was {second}"),
    ] {
        assert!(facts.contains(&fact.to_owned()), "{fact}: {facts:?}");
    }
    assert_eq!(
        facts.iter().filter(|f| *f == "isrc USUM70740306").count(),
        1,
        "{facts:?}"
    );
    // The ISRC's own page keys the ISRC first, then the recording that stands for both; the
    // second recording's own page keys that recording too, not itself.
    let page = rows(keys, ids[&pages[2]].clone()).await;
    assert_eq!(
        page,
        [
            "isrc:USUM70740306 musicbrainz_entity musicbrainz".to_owned(),
            format!("mb:recording:{first} musicbrainz_entity musicbrainz"),
        ],
        "{page:?}"
    );
    let other_page = rows(keys, ids[&pages[1]].clone()).await;
    assert!(
        other_page.contains(&format!(
            "mb:recording:{first} musicbrainz_entity musicbrainz"
        )) && !other_page.iter().any(|k| k.contains(second)),
        "{other_page:?}"
    );
    assert!(rows(
        "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1",
        ids[&pages[1]].clone()
    )
    .await
    .contains(&format!("mbid_was {second}")),);
    // One group: the track, both recordings' pages and the ISRC page.
    let group = "SELECT coalesce(group_id,'-') FROM group_unit WHERE resource_id=$1";
    let joined = rows(group, ids[tidal].clone()).await;
    assert_ne!(joined, ["-"]);
    for page in &pages {
        assert_eq!(rows(group, ids[page].clone()).await, joined, "{page}");
    }
    // Recordings that disagree: another artist, the ISRC a fact only; 4.5 s apart, the page's
    // 4:46 picks the one within 3 s (…23), keyed by its MBID alone.
    assert!(
        !rows(keys, ids[other_artist].clone())
            .await
            .iter()
            .any(|k| k.starts_with("isrc:") || k.starts_with("mb:recording:")),
        "{:?}",
        rows(keys, ids[other_artist].clone()).await
    );
    let picked = rows(keys, ids[far_apart].clone()).await;
    assert!(
        picked.contains(
            &"mb:recording:00000000-0000-4000-8000-000000000023 service tidal".to_owned()
        ),
        "{picked:?}"
    );
    assert!(!picked.iter().any(|k| k.starts_with("isrc:")), "{picked:?}");
    for id in [other_artist, far_apart] {
        assert_eq!(rows(group, ids[id].clone()).await, ["-"], "{id}");
    }
    // MusicBrainz was asked for the ISRC and each recording once (cached for the sources after).
    let seen = t.seen.lock().unwrap().clone();
    assert_eq!(
        seen.iter()
            .filter(|s| s.contains(&format!("/ws/2/recording/{first}")))
            .count(),
        1,
        "{seen:?}"
    );
}

/// One recording stands for a set of agreeing duplicates on every path that keys a recording:
/// a Wikidata item naming the other duplicate (P4404), the overlapping sets a member's ISRCs
/// reach (…32 shares an ISRC with …31 and another with …33: …31 stands for all three, from a
/// page with the second ISRC and from each recording's own page), an agreeing ISRC after a
/// recording's fourth (…36's fifth, shared with …35), and a recording page MusicBrainz answers
/// over its cap, which keys nothing. No resource carries two recording keys, and `key=mbid:` with
/// the other duplicate's MBID still finds its page.
#[sqlx::test(migrations = "../../migrations")]
async fn one_recording_stands_for_its_duplicates_on_every_path(pool: sqlx::PgPool) {
    if !needs_also_on(&["service", "musicbrainz", "musicbrainz_entity", "wikidata"]) {
        return;
    }
    use tower::ServiceExt;
    let first = "4da0e503-0cef-4dd7-a5b7-b08bea3db145";
    let second = "6a5c430a-8035-4217-97ac-ffa395f55bf9";
    let rec = |n: &str| format!("00000000-0000-4000-8000-0000000000{n}");
    let page = |mbid: &str| format!("https://musicbrainz.org/recording/{mbid}");
    let tidal = "https://tidal.com/track/3524506";
    let chain = "https://tidal.com/track/1000003";
    let fifth = "https://tidal.com/track/1000005";
    let over_cap = page(BIG_RECORDING);
    let mut ids = std::collections::BTreeMap::new();
    for (uri, isrc) in [
        (tidal, Some("USUM70740306")),
        (chain, Some("ZZCHN2600002")),
        (fifth, None),
        (page(second).as_str(), None),
        (page(&rec("32")).as_str(), None),
        (page(&rec("33")).as_str(), None),
        (page(&rec("36")).as_str(), None),
        (over_cap.as_str(), None),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicRecording");
        if let Some(isrc) = isrc {
            d.name = Some("A track".into());
            d.attributes.insert("isrc".into(), isrc.into());
            d.attributes.insert("artist".into(), "Someone".into());
            d.attributes.insert("duration".into(), "PT3M20S".into());
        }
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        // Referenced, so search lists it (a previewed-only resource is no search result).
        sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES($1,repeat('a',52),'tag','/pub/test/tags/'||$1,'music',now())")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        ids.insert(uri.to_owned(), id);
    }
    // A resource another source keyed by the over-cap recording (no source reads its link; its
    // key is written after the drain, as a run of that source would have left it).
    let elsewhere = "https://example.org/big-recording-elsewhere";
    let elsewhere_id = store::ensure_resource(&pool, elsewhere).await.unwrap();
    let mut d = ResourceMeta::new(elsewhere, "jsonld", 86400);
    d.set_type("MusicRecording");
    store::save_document(&pool, &elsewhere_id, 0, &d)
        .await
        .unwrap();
    ids.insert(elsewhere.to_owned(), elsewhere_id.clone());
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    sqlx::query("INSERT INTO resource_key(resource_id,key,source,via,expires_at) VALUES($1,$2,'wikidata','wikidata',now()+interval '1 day')")
        .bind(&elsewhere_id)
        .bind(format!("mb:recording:{BIG_RECORDING}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO group_dirty(resource_id) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(&elsewhere_id)
        .execute(&pool)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let group = "SELECT coalesce(group_id,'-') FROM group_unit WHERE resource_id=$1";
    let recording_keys = "SELECT DISTINCT key FROM resource_key WHERE resource_id=$1 AND key LIKE 'mb:recording:%' ORDER BY key";
    // Wikidata's item names 6a5c430a; the track keys 4da0e503 alone, from Wikidata too.
    let keys = "SELECT key||' '||source FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\",source";
    let track = rows(keys, ids[tidal].clone()).await;
    assert!(
        track.contains(&format!("mb:recording:{first} service")),
        "{track:?}"
    );
    assert!(
        track.contains(&"wikidata:Q77000001 wikidata".to_owned()),
        "{track:?}"
    );
    assert!(!track.iter().any(|k| k.contains(second)), "{track:?}");
    // Overlapping sets: the page with the second ISRC and both recordings' pages key …31.
    for uri in [chain, &page(&rec("32")), &page(&rec("33"))] {
        assert_eq!(
            rows(recording_keys, ids[uri].clone()).await,
            [format!("mb:recording:{}", rec("31"))],
            "{uri}"
        );
    }
    // The agreeing ISRC after the fourth: the track MusicBrainz relates to …36 keys …35, and so
    // does …36's own page.
    for uri in [fifth, &page(&rec("36"))] {
        assert_eq!(
            rows(recording_keys, ids[uri].clone()).await,
            [format!("mb:recording:{}", rec("35"))],
            "{uri}"
        );
    }
    // An over-cap recording page keys its own MBID, as its link alone proves, and keeps its group
    // with a resource another source keyed by that recording.
    assert_eq!(
        rows(recording_keys, ids[&over_cap].clone()).await,
        [format!("mb:recording:{BIG_RECORDING}")]
    );
    let big_group = rows(group, ids[&over_cap].clone()).await;
    assert_ne!(big_group, ["-"]);
    assert_eq!(rows(group, ids[elsewhere].clone()).await, big_group);
    // Never two recording keys on one resource.
    for (uri, id) in &ids {
        assert!(
            rows(recording_keys, id.clone()).await.len() <= 1,
            "{uri}: {:?}",
            rows(recording_keys, id.clone()).await
        );
    }
    // One group each: the Walking Disaster track with 6a5c430a's page; the chain's three.
    let walking = rows(group, ids[tidal].clone()).await;
    assert_ne!(walking, ["-"]);
    assert_eq!(rows(group, ids[&page(second)].clone()).await, walking);
    let chained = rows(group, ids[chain].clone()).await;
    assert_ne!(chained, ["-"]);
    for uri in [&page(&rec("32")), &page(&rec("33"))] {
        assert_eq!(rows(group, ids[uri].clone()).await, chained, "{uri}");
    }
    // The other duplicate's MBID still finds its page, as `mbid_was`.
    let app = api::router(AppState::new(pool.clone(), Config::default()).unwrap());
    let mut request = axum::http::Request::builder()
        .uri(format!("/v1/search?key=mbid:{second}"))
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let found: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let hits: Vec<&str> = found["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert!(hits.contains(&ids[&page(second)].as_str()), "{found}");
}

/// With Deezer's API on: a Deezer album's own barcode is a key, iTunes names the one Apple album
/// for it, and the tagged Apple link joins (Cut to the Feeling). A TIDAL track's own ISRC names
/// the one Deezer track. Off by default, nothing asks Deezer.
/// Spotify's own record of a track (`spotify`): its ISRC, which MusicBrainz gives to one
/// recording, joins the track to that recording's page.
#[sqlx::test(migrations = "../../migrations")]
async fn a_spotify_track_joins_the_musicbrainz_recording(pool: sqlx::PgPool) {
    if !needs_also_on(&["spotify", "musicbrainz", "musicbrainz_entity"]) {
        return;
    }
    let mut ids = vec![];
    for (uri, ty) in [
        (
            "https://open.spotify.com/track/7tFiyTwD0nx5a1eklYtX2J",
            "MusicRecording",
        ),
        (
            "https://musicbrainz.org/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69",
            "MusicRecording",
        ),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type(ty);
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    let mut config = Config::default();
    config.sections.set(
        "spotify",
        serde_json::json!({"client_id": "hubs-id", "client_secret": "hubs-secret"}),
    );
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(config),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key||' '||source FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\"",
    )
    .bind(&ids[0])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(
        keys.contains(&"isrc:GBUM71029604 spotify".to_owned()),
        "{keys:?}"
    );
    let group = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT group_id FROM group_unit WHERE resource_id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let track = group(ids[0].clone()).await;
    assert!(track.is_some(), "{keys:?}");
    assert_eq!(group(ids[1].clone()).await, track);
}

/// A YouTube video MusicBrainz relates to a music video (a video recording) counts as the one
/// song MusicBrainz names it the music video of: Queen's video of Bohemian Rhapsody takes the
/// song's recording key and ISRCs, keeps its own MBID as `video_mbid`, stays a video and joins the
/// song's group. A music video of two songs (Boards of Canada) keeps its own recording only.
#[sqlx::test(migrations = "../../migrations")]
async fn a_music_video_counts_as_its_song(pool: sqlx::PgPool) {
    if !needs_also_on(&["musicbrainz", "musicbrainz_entity"]) {
        return;
    }
    let song = "b1a9c0e9-d987-4042-ae91-78d6a3267d69";
    let mut ids = vec![];
    for (uri, ty) in [
        ("https://www.youtube.com/watch?v=fJ9rUzIMcZQ", "VideoObject"),
        (
            "https://musicbrainz.org/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69",
            "MusicRecording",
        ),
        ("https://www.youtube.com/watch?v=74NluS3jzTo", "VideoObject"),
        // A track MusicBrainz relates to a song's recording (Paranoid Android): no relations read.
        (
            "https://open.spotify.com/track/6LgJvl0Xdtc73RJ1mmpotq",
            "MusicRecording",
        ),
        // The video's own MusicBrainz page: it keeps the video's key, but keys the YouTube
        // video it names by the song's.
        (
            "https://musicbrainz.org/recording/3eea5cf7-feba-49bc-be94-1b155dbcb165",
            "MusicRecording",
        ),
        // A video whose song can't be read keeps its own recording, on its page too.
        ("https://www.youtube.com/watch?v=zzzzzzzzza1", "VideoObject"),
        (
            "https://musicbrainz.org/recording/00000000-0000-4000-8000-0000000000a1",
            "MusicRecording",
        ),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "media", 86400);
        d.set_type(ty);
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    let keys = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT key FROM resource_key WHERE resource_id=$1 AND source='musicbrainz' ORDER BY key COLLATE \"C\"",
            )
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let video = keys(ids[0].clone()).await;
    assert!(
        video.contains(&format!("mb:recording:{song}"))
            && video.contains(&"isrc:GBUM71029604".to_owned())
            && !video.iter().any(|k| k.contains("3eea5cf7")),
        "{video:?}"
    );
    let facts = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (String, String)>(
                "SELECT name, value FROM resource_fact WHERE resource_id=$1 AND source='musicbrainz' AND name IN ('mbid','video_mbid','duration') ORDER BY name",
            )
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    // The song's MBID; the video's own MBID and length (363 s; the song runs 355 s).
    let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    assert_eq!(
        facts(ids[0].clone()).await,
        [
            pair("duration", "363"),
            pair("mbid", song),
            pair("video_mbid", "3eea5cf7-feba-49bc-be94-1b155dbcb165")
        ]
    );
    assert!(!facts(ids[2].clone())
        .await
        .iter()
        .any(|(k, _)| k == "video_mbid"));
    let ty: String = sqlx::query_scalar("SELECT type FROM resource WHERE id=$1")
        .bind(&ids[0])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(ty, "VideoObject");
    let group = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT group_id FROM group_unit WHERE resource_id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let joined = group(ids[0].clone()).await;
    assert!(joined.is_some());
    assert_eq!(group(ids[1].clone()).await, joined);
    // The video's page names the YouTube video under the song's key, so the video stays in the
    // song's group; the page itself (the video's recording) is not in it.
    let derived: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT uri, key FROM derived_link WHERE resource_id=$1 ORDER BY uri")
            .bind(&ids[4])
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        derived.iter().any(|(uri, key)| uri.contains("fJ9rUzIMcZQ")
            && key.as_deref() == Some(&format!("mb:recording:{song}")[..])),
        "{derived:?}"
    );
    assert!(
        !derived
            .iter()
            .any(|(_, key)| key.as_deref().is_some_and(|k| k.contains("3eea5cf7"))),
        "{derived:?}"
    );
    let page_keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM resource_key WHERE resource_id=$1 AND key LIKE 'mb:%' ORDER BY key",
    )
    .bind(&ids[4])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        page_keys,
        ["mb:recording:3eea5cf7-feba-49bc-be94-1b155dbcb165"]
    );
    assert_ne!(group(ids[4].clone()).await, joined);
    // A song that can't be read: the video keeps its own recording, with no `video_mbid`.
    assert_eq!(
        keys(ids[5].clone()).await,
        ["mb:recording:00000000-0000-4000-8000-0000000000a1"]
    );
    assert!(!facts(ids[5].clone())
        .await
        .iter()
        .any(|(k, _)| k == "video_mbid"));
    let derived: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT uri, key FROM derived_link WHERE resource_id=$1 ORDER BY uri")
            .bind(&ids[6])
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        derived.iter().any(|(uri, key)| uri.contains("zzzzzzzzza1")
            && key.as_deref() == Some("mb:recording:00000000-0000-4000-8000-0000000000a1")),
        "{derived:?}"
    );
    assert_eq!(group(ids[6].clone()).await, group(ids[5].clone()).await);
    // Two songs: the video keeps its own recording, and no song's.
    assert_eq!(
        keys(ids[2].clone()).await,
        ["mb:recording:031fa5fa-05a1-4fa8-87e0-ac9978dea987"]
    );
    // The video is still found by its own MBID (search lists referenced links).
    sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES ($1,repeat('a',52),'tag','/pub/test/tags/video','music',now())")
        .bind(&ids[0])
        .execute(&pool)
        .await
        .unwrap();
    let app = api::router(AppState::new(pool.clone(), Config::default()).unwrap());
    let mut request = axum::http::Request::builder()
        .uri("/v1/search?key=mbid:3eea5cf7-feba-49bc-be94-1b155dbcb165")
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
    ));
    let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let found: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        found["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|i| i["id"] == ids[0].as_str())),
        "{found}"
    );
    // Only a video recording's relations are read.
    let seen = t.seen.lock().unwrap().clone();
    let mut rels: Vec<&String> = seen
        .iter()
        .filter(|s| s.contains("inc=recording-rels&"))
        .collect();
    rels.sort();
    rels.dedup();
    assert_eq!(rels.len(), 3, "{seen:?}");
    assert!(!rels.iter().any(|s| s.contains(song)), "{rels:?}");
}

/// A Spotify track while Spotify answers nothing: MusicBrainz relates its URL to a recording
/// (Paranoid Android), and the track joins that recording's TIDAL and Apple Music tracks.
/// Spotify refusing the app (403, its owner without Premium) or having no credentials at all,
/// the lookup by URL is the same: it starts from no Spotify key.
async fn spotify_falls_back_to_musicbrainz(pool: sqlx::PgPool, spotify: Option<&str>) {
    if !needs_also_on(&["spotify", "musicbrainz"]) {
        return;
    }
    let mut ids = vec![];
    for uri in [
        "https://open.spotify.com/track/6LgJvl0Xdtc73RJ1mmpotq",
        "https://tidal.com/track/58990512",
        "https://music.apple.com/song/1097861770",
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicRecording");
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    let mut config = Config::default();
    if let Some(pair) = spotify {
        config.sections.set(
            "spotify",
            serde_json::json!({"client_id": pair, "client_secret": pair}),
        );
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(config),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let seen = t.seen.lock().unwrap().clone();
    let asked: Vec<&String> = seen.iter().filter(|s| s.contains("spotify.com/")).collect();
    let (expected, error): (&[&str], _) = match spotify {
        Some(_) => (
            &[
                "accounts.spotify.com/api/token",
                "api.spotify.com/v1/tracks/6LgJvl0Xdtc73RJ1mmpotq",
            ],
            None,
        ),
        None => (&[], None),
    };
    assert_eq!(asked, expected, "{seen:?}");
    // MusicBrainz was asked for the URL as it stores it (in the batch of the run's links).
    assert!(
        seen.iter()
            .any(|s| s.starts_with("musicbrainz.org/ws/2/url?")
                && s.contains(
                    "resource=https%3A%2F%2Fopen.spotify.com%2Ftrack%2F6LgJvl0Xdtc73RJ1mmpotq&"
                )),
        "{seen:?}"
    );
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key||' '||source FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\"",
    )
    .bind(&ids[0])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        keys,
        [
            "isrc:GBAYE9701376 musicbrainz",
            "isrc:GBBKS1700108 musicbrainz",
            "mb:recording:9f9cf187-d6f9-437f-9d98-d59cdbd52757 musicbrainz",
        ]
    );
    // The refusal fails no run; what MusicBrainz gave stands.
    let last_error: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM also_on_dirty WHERE resource_id=$1")
            .bind(&ids[0])
            .fetch_optional(&pool)
            .await
            .unwrap()
            .flatten();
    assert_eq!(last_error, error);
    common::drain_groups(&pool, &Default::default()).await;
    let mut groups = vec![];
    for id in &ids {
        let group: Option<String> =
            sqlx::query_scalar("SELECT group_id FROM group_unit WHERE resource_id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        groups.push(group);
    }
    assert!(groups[0].is_some(), "{keys:?}");
    assert_eq!(
        groups,
        [groups[0].clone(), groups[0].clone(), groups[0].clone()]
    );
}
#[sqlx::test(migrations = "../../migrations")]
async fn a_spotify_track_spotify_refuses_joins_by_its_musicbrainz_url(pool: sqlx::PgPool) {
    spotify_falls_back_to_musicbrainz(pool, Some("premium-hold")).await;
}
#[sqlx::test(migrations = "../../migrations")]
async fn a_spotify_track_without_credentials_joins_by_its_musicbrainz_url(pool: sqlx::PgPool) {
    spotify_falls_back_to_musicbrainz(pool, None).await;
}

/// An Apple Music track plays iTunes' 30-second preview: the `itunes` source hears of it
/// (recorded: Radiohead's "Paranoid Android"), the card is read again to take it, and the
/// hints give it as a preview. Another track iTunes has no song for hears of none.
#[sqlx::test(migrations = "../../migrations")]
async fn an_apple_music_track_plays_its_itunes_preview(pool: sqlx::PgPool) {
    if !needs_also_on(&["itunes"]) {
        return;
    }
    let mut ids = vec![];
    for uri in [
        "https://music.apple.com/us/album/ok-computer/1097861387?i=1097861770",
        "https://music.apple.com/us/album/ok-computer/1097861387?i=1",
    ] {
        let uri = pinakes_core::music::parse(uri).unwrap().canonical;
        let id = store::ensure_resource(&pool, &uri).await.unwrap();
        let mut d = ResourceMeta::new(&uri, "media", 86400);
        d.set_type("MusicRecording");
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    sqlx::query("UPDATE resource SET next_attempt_at=now()+interval '1 day'")
        .execute(&pool)
        .await
        .unwrap();
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("INSERT INTO also_on_dirty(resource_id) SELECT id FROM resource ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let hints = also_on::media::type_hints(&pool, &ids).await.unwrap();
    let (source, preview) = hints[&ids[0]].stream.clone().unwrap();
    assert_eq!(source, "itunes");
    assert_eq!(
        preview,
        pinakes_core::model::Stream {
            url: "https://audio-ssl.itunes.apple.com/itunes-assets/AudioPreview211/v4/67/6c/04/676c04b5-624a-6101-2d63-dc9c971e2a4e/mzaf_680078368934998544.plus.aac.p.m4a".into(),
            media_type: "audio/mp4".into(),
            duration_s: None,
            preview: true,
        }
    );
    assert!(hints.get(&ids[1]).and_then(|h| h.stream.as_ref()).is_none());
    // The card without a stream is read again now; the one with nothing heard is not.
    let due = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, bool>("SELECT next_attempt_at<=now() FROM resource WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert!(due(ids[0].clone()).await);
    assert!(!due(ids[1].clone()).await);
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_deezer_barcode_names_the_apple_album_as_a_maybe(pool: sqlx::PgPool) {
    // Deezer's barcode and iTunes' album for it are the two sources' work.
    if !needs_also_on(&["deezer", "itunes"]) {
        return;
    }
    let deezer = "https://www.deezer.com/album/41839661";
    // Tagged in any storefront, the album's resource is its storefront-less root.
    let apple = "https://music.apple.com/album/1445304934";
    let tidal = "https://tidal.com/track/534050211";
    let mut ids = vec![];
    for (uri, kind) in [
        (deezer, "MusicAlbum"),
        (apple, "MusicAlbum"),
        (tidal, "MusicRecording"),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type(kind);
        if uri == tidal {
            d.attributes.insert("isrc".into(), "GBUM71029604".into());
        }
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    let run = |config: Config| {
        let pool = pool.clone();
        async move {
            let t = Arc::new(Recorded {
                seen: Mutex::default(),
            });
            let cx = also_on::Context {
                egress: egress(t.clone()),
                config: Arc::new(config),
            };
            sqlx::query("INSERT INTO also_on_dirty(resource_id) SELECT id FROM resource ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=now()")
                .execute(&pool)
                .await
                .unwrap();
            also_on::drain(&pool, &cx, &also_on::registry(), 100)
                .await
                .unwrap();
            let seen = t.seen.lock().unwrap().clone();
            seen
        }
    };
    // Switched off: nothing asks Deezer.
    let mut off = Config::default();
    off.also_on.sources.insert(
        "deezer".into(),
        also_on::SourceOptions {
            enabled: Some(false),
            ..Default::default()
        },
    );
    off.validate().unwrap();
    let seen = run(off).await;
    assert!(
        !seen.iter().any(|s| s.starts_with("api.deezer.com")),
        "{seen:?}"
    );
    let mut on = Config::default();
    on.also_on.sources.insert(
        "deezer".into(),
        also_on::SourceOptions {
            enabled: Some(true),
            ..Default::default()
        },
    );
    on.validate().unwrap();
    let seen = run(on).await;
    assert!(
        seen.contains(&"api.deezer.com/album/41839661?".to_owned()),
        "{seen:?}"
    );
    common::drain_groups(&pool, &Default::default()).await;
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        rows(
            "SELECT key||' '||source FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\"",
            ids[0].clone()
        )
        .await,
        ["upc:0602557656527 deezer"]
    );
    // iTunes' one answer for the barcode carries no barcode to read back: a maybe, no key, and
    // the tagged Apple album does not join through it.
    assert_eq!(
        rows(
            "SELECT uri||' '||via||' '||coalesce(key,kind) FROM derived_link WHERE resource_id=$1 AND source='itunes'",
            ids[0].clone()
        )
        .await,
        ["https://music.apple.com/album/1445304934 itunes maybe"]
    );
    common::drain_groups(&pool, &Default::default()).await;
    assert!(!common::one_group(&pool, &[&ids[0], &ids[1]]).await);
    assert_eq!(
        rows(
            "SELECT uri||' '||via||' '||key FROM derived_link WHERE resource_id=$1 AND source='deezer'",
            ids[2].clone()
        )
        .await,
        ["https://www.deezer.com/track/3541552051 deezer isrc:GBUM71029604"]
    );
}

/// Two Wikidata item links in one batch: one read for both, each item's own read from the cache.
#[sqlx::test(migrations = "../../migrations")]
async fn item_links_are_read_in_one_request(pool: sqlx::PgPool) {
    // The items' reads are the wikidata_item source's.
    if !needs_also_on(&["wikidata_item"]) {
        return;
    }
    for q in ["Q202996", "Q33328630"] {
        let uri = format!("https://www.wikidata.org/wiki/{q}");
        let id = store::ensure_resource(&pool, &uri).await.unwrap();
        let d = ResourceMeta::new(&uri, "web", 86400);
        store::save_document(&pool, &id, 0, &d).await.unwrap();
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let seen = t.seen.lock().unwrap().clone();
    let reads: Vec<&String> = seen
        .iter()
        .filter(|s| s.contains("action=wbgetentities"))
        .collect();
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert!(reads[0].contains("ids=Q202996%7CQ33328630"), "{reads:?}");
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM resource_key WHERE source='wikidata_item' ORDER BY key COLLATE \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(keys, ["wikidata:Q202996", "wikidata:Q33328630"]);
}

/// A MusicBrainz page is its own hub: the recording's page carries its keys and lists its links
/// (keyed by it), so it joins the TIDAL track its ISRC names; the page of an ISRC one recording
/// has joins too; an ISRC two recordings have names neither (a fact, no key); the artist's page
/// joins the TIDAL artist.
#[sqlx::test(migrations = "../../migrations")]
async fn a_musicbrainz_page_is_its_own_hub(pool: sqlx::PgPool) {
    // A MusicBrainz page's keys are the musicbrainz_entity source's; the event pages are read by
    // `performers`. Each part is checked when the build has its source.
    let (entity_pages, event_pages) = (
        has_also_on(&["musicbrainz_entity"]),
        has_also_on(&["performers"]),
    );
    if !entity_pages && !event_pages {
        return;
    }
    let recording = "https://musicbrainz.org/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69";
    let single = "https://musicbrainz.org/isrc/GBUM71029604";
    let shared = "https://musicbrainz.org/isrc/GBCEE0100112";
    let artist = "https://musicbrainz.org/artist/a74b1b7f-71a5-4011-9441-d0b5e4122711";
    let many = "https://musicbrainz.org/isrc/ZZAAA2600010";
    let merged = "https://musicbrainz.org/recording/00000000-0000-4000-8000-00000000000d";
    let merged_many = "https://musicbrainz.org/recording/00000000-0000-4000-8000-00000000000e";
    let concert = "https://www.songkick.com/concerts/43402127-radiohead-at-rac-arena";
    let vouched = "https://www.songkick.com/concerts/1-vouched-beside-a-busy-lookup";
    let hostile = "https://evil.example/gig";
    let elsewhere = "https://www.bandsintown.com/e/1-radiohead-somewhere";
    let redirected = "https://www.songkick.com/concerts/8-redirected-off-site";
    let moved = "https://www.songkick.com/concerts/9-moved";
    let unrecorded = "https://www.songkick.com/concerts/10-no-provenance";
    let revoked = "https://evil.example/revoked";
    let legacy = "https://www.songkick.com/concerts/11-stored-with-an-old-key";
    let over_cap = "https://www.songkick.com/concerts/7-over-cap";
    let busy = "https://www.songkick.com/concerts/2-busy-lookup-alone";
    let lineup = "https://www.songkick.com/concerts/3-three-acts";
    let festival = "https://www.songkick.com/concerts/4-one-keyed-one-busy";
    let busy_batch = "https://www.songkick.com/concerts/5-busy-batch";
    let incomplete = "https://www.songkick.com/concerts/6-incomplete-answer";
    let tidal = "https://tidal.com/track/534050211";
    let tidal_artist = "https://tidal.com/artist/64518";
    let mut ids = std::collections::BTreeMap::new();
    for (uri, ty) in [
        (recording, "MusicRecording"),
        (single, "MusicRecording"),
        (shared, "MusicRecording"),
        (many, "MusicRecording"),
        (merged, "MusicRecording"),
        (merged_many, "MusicRecording"),
        (concert, "MusicEvent"),
        (vouched, "MusicEvent"),
        (hostile, "MusicEvent"),
        (elsewhere, "MusicEvent"),
        (redirected, "MusicEvent"),
        (moved, "MusicEvent"),
        (unrecorded, "MusicEvent"),
        (revoked, "MusicEvent"),
        (legacy, "MusicEvent"),
        (over_cap, "MusicEvent"),
        (busy, "MusicEvent"),
        (lineup, "MusicEvent"),
        (festival, "MusicEvent"),
        (busy_batch, "MusicEvent"),
        (incomplete, "MusicEvent"),
        (artist, "MusicGroup"),
        (tidal, "MusicRecording"),
        (tidal_artist, "MusicGroup"),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "web", 86400);
        d.set_type(ty);
        if uri == tidal {
            // TIDAL's own page states its ISRC (a key).
            d.attributes.insert("isrc".into(), "GBUM71029604".into());
        }
        if uri == concert {
            // As Songkick's JSON-LD names the performer: its own artist page, with tracking.
            d.start = Some("2027-05-03T19:30:00Z".parse().unwrap());
            d.event.performers = vec![pinakes_core::event::Performer {
                name: "Radiohead".into(),
                links: vec!["https://www.songkick.com/artists/253846-radiohead?utm_medium=organic&utm_source=microformat".into()],
            }];
        }
        if uri == lineup {
            // Three acts: one MusicBrainz knows, two it doesn't. One batched request for all.
            d.start = Some("2027-07-01T20:00:00Z".parse().unwrap());
            d.event.performers = ["253846-radiohead", "999999-unknown", "888888-also-unknown"]
                .into_iter()
                .map(|slug| pinakes_core::event::Performer {
                    name: slug.to_owned(),
                    links: vec![format!("https://www.songkick.com/artists/{slug}")],
                })
                .collect();
        }
        if uri == festival {
            // Two acts: one the page names by its MusicBrainz page, one whose Songkick link
            // MusicBrainz is busy on.
            d.start = Some("2027-08-01T20:00:00Z".parse().unwrap());
            d.event.performers = vec![
                pinakes_core::event::Performer {
                    name: "Radiohead".into(),
                    links: vec![
                        "https://musicbrainz.org/artist/a74b1b7f-71a5-4011-9441-d0b5e4122711"
                            .into(),
                    ],
                },
                pinakes_core::event::Performer {
                    name: "Busy Act".into(),
                    links: vec!["https://www.songkick.com/artists/503503-busy".into()],
                },
            ];
        }
        if uri == busy_batch || uri == incomplete {
            // busy_batch: one act the page names by its MusicBrainz page, one with two links
            // MusicBrainz is busy on as a batch (each alone would be unknown). incomplete: the
            // batch's answer lists Radiohead and leaves 666666 out of a larger count.
            d.start = Some("2027-09-01T20:00:00Z".parse().unwrap());
            let (first, second) = if uri == busy_batch {
                (
                    vec!["https://musicbrainz.org/artist/a74b1b7f-71a5-4011-9441-d0b5e4122711"],
                    vec![
                        "https://www.songkick.com/artists/777777-busy-batch",
                        "https://www.songkick.com/artists/555555-unknown",
                    ],
                )
            } else {
                (
                    vec!["https://www.songkick.com/artists/253846-radiohead"],
                    vec!["https://www.songkick.com/artists/666666-left-out"],
                )
            };
            d.event.performers = [("First", first), ("Second", second)]
                .into_iter()
                .map(|(name, links)| pinakes_core::event::Performer {
                    name: name.into(),
                    links: links.into_iter().map(str::to_owned).collect(),
                })
                .collect();
        }
        if uri == over_cap {
            // Two acts whose batched answer is over its cap.
            d.start = Some("2027-06-03T20:00:00Z".parse().unwrap());
            d.event.performers = ["253846-radiohead", "444444-huge"]
                .into_iter()
                .map(|slug| pinakes_core::event::Performer {
                    name: slug.to_owned(),
                    links: vec![format!("https://www.songkick.com/artists/{slug}")],
                })
                .collect();
        }
        if uri == redirected || uri == moved || uri == unrecorded || uri == legacy {
            // A Songkick concert naming Radiohead's Songkick page, read from wherever the fetch
            // ended (below).
            d.start = Some("2027-06-04T20:00:00Z".parse().unwrap());
            d.event.performers = vec![pinakes_core::event::Performer {
                name: "Radiohead".into(),
                links: vec!["https://www.songkick.com/artists/253846-radiohead".into()],
            }];
        }
        if uri == revoked {
            // A page on no performer's service, whose Songkick link MusicBrainz is busy on.
            d.start = Some("2027-06-05T20:00:00Z".parse().unwrap());
            d.event.performers = vec![pinakes_core::event::Performer {
                name: "Someone".into(),
                links: vec!["https://www.songkick.com/artists/503503-busy".into()],
            }];
        }
        if uri == hostile || uri == elsewhere {
            // Any page can name any artist's pages for its performer: hostile its Songkick and
            // MusicBrainz pages, elsewhere (a Bandsintown event) its Songkick page.
            d.start = Some("2027-06-02T20:00:00Z".parse().unwrap());
            let mut links = vec!["https://www.songkick.com/artists/253846-radiohead".to_owned()];
            if uri == hostile {
                links.push(
                    "https://musicbrainz.org/artist/a74b1b7f-71a5-4011-9441-d0b5e4122711".into(),
                );
            }
            d.event.performers = vec![pinakes_core::event::Performer {
                name: "Radiohead".into(),
                links,
            }];
        }
        if uri == vouched || uri == busy {
            d.start = Some("2027-06-01T20:00:00Z".parse().unwrap());
            let mut links = vec!["https://www.songkick.com/artists/503503-busy".to_owned()];
            if uri == vouched {
                links.push(
                    "https://musicbrainz.org/artist/a74b1b7f-71a5-4011-9441-d0b5e4122711".into(),
                );
            }
            d.event.performers = vec![pinakes_core::event::Performer {
                name: "Someone".into(),
                links,
            }];
        }
        // Where the page came from, after redirects: the page itself, but off-site for the
        // redirected one, another Songkick page for the moved one, and nothing said for one
        // stored without it.
        if uri != unrecorded && uri != legacy {
            let from = if uri == redirected {
                "https://evil.example/gig"
            } else if uri == moved {
                concert
            } else {
                uri
            };
            d.event.read_from(&common::fetched(
                url::Url::parse(from).unwrap(),
                200,
                "text/html".into(),
                vec![],
            ));
        }
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.insert(uri, id);
    }
    // A card stored with its provenance under another key (the address it was asked for, as an
    // earlier build wrote it): that key is not read back.
    sqlx::query(
        "UPDATE resource SET doc=doc||jsonb_build_object('performers_from',uri) WHERE id=$1",
    )
    .bind(&ids[legacy])
    .execute(&pool)
    .await
    .unwrap();
    // Keys an earlier run left: one the rule no longer allows (the revoked page owns no link),
    // one it allows (the busy concert is Songkick's).
    for page in [revoked, busy] {
        sqlx::query("INSERT INTO resource_key(resource_id,key,source,via,expires_at) VALUES($1,'mb:artist:a74b1b7f-71a5-4011-9441-d0b5e4122711','performers','musicbrainz',now()+interval '30 days')")
            .bind(&ids[page])
            .execute(&pool)
            .await
            .unwrap();
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let group = "SELECT coalesce(group_id,'-') FROM group_unit WHERE resource_id=$1";
    if entity_pages {
        let keys = "SELECT key FROM resource_key WHERE resource_id=$1 AND source='musicbrainz_entity' ORDER BY key COLLATE \"C\"";
        let mbid = "mb:recording:b1a9c0e9-d987-4042-ae91-78d6a3267d69".to_owned();
        assert!(rows(keys, ids[recording].clone()).await.contains(&mbid));
        let isrc_keys = rows(keys, ids[single].clone()).await;
        assert!(
            isrc_keys.contains(&mbid) && isrc_keys.contains(&"isrc:GBUM71029604".to_owned()),
            "{isrc_keys:?}"
        );
        // An ISRC on two recordings that agree (the album version and its remaster) keys the ISRC
        // and both recordings.
        let shared_keys = rows(keys, ids[shared].clone()).await;
        for key in [
            "isrc:GBCEE0100112",
            "mb:recording:b1a9c0e9-d987-4042-ae91-78d6a3267d69",
        ] {
            assert!(
                shared_keys.contains(&key.to_owned()),
                "{key}: {shared_keys:?}"
            );
        }
        // The remaster's MBID is a fact of the page, never a key: the album version stands for both.
        assert!(
            !shared_keys.iter().any(|k| k.contains("dc2f9b64")),
            "{shared_keys:?}"
        );
        // A page whose MBID was merged into the recording keys the recording, keeps the old MBID as a
        // fact, joins, and is found by the old MBID.
        assert!(rows(keys, ids[merged].clone()).await.contains(&mbid));
        assert_eq!(
            rows(
                "SELECT value FROM resource_fact WHERE resource_id=$1 AND name='mbid_was'",
                ids[merged].clone()
            )
            .await,
            ["00000000-0000-4000-8000-00000000000d"]
        );
        {
            use tower::ServiceExt;
            // Search lists tagged links only.
            sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES($1,repeat('a',52),'tag','/pub/test/tags/'||$1,'music',now())")
            .bind(&ids[merged])
            .execute(&pool)
            .await
            .unwrap();
            let app = api::router(AppState::new(pool.clone(), Config::default()).unwrap());
            let mut request = axum::http::Request::builder()
                .uri("/v1/search?key=mbid:00000000-0000-4000-8000-00000000000d")
                .body(axum::body::Body::empty())
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
            ));
            let response = app.oneshot(request).await.unwrap();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            let found: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let hits: Vec<&str> = found["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["id"].as_str().unwrap())
                .collect();
            assert_eq!(hits, [ids[merged].as_str()], "{found}");
        }
        // A merged recording with 32 ISRCs (the facts cap) keeps its MBIDs: the cap cuts ISRCs first.
        let facts = rows(
        "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 ORDER BY name COLLATE \"C\",value COLLATE \"C\"",
        ids[merged_many].clone(),
    )
    .await;
        assert_eq!(facts.len(), 32, "{facts:?}");
        assert!(facts.contains(&"mbid 00000000-0000-4000-8000-00000000000f".to_owned()));
        assert!(facts.contains(&"mbid_was 00000000-0000-4000-8000-00000000000e".to_owned()));
        // An ISRC page keys its own ISRC even when its recording has more than the eight that fit.
        assert!(rows(keys, ids[many].clone())
            .await
            .contains(&"isrc:ZZAAA2600010".to_owned()));
        // The agreeing recordings' facts as one: the ISRC once, both MBIDs.
        let shared_facts = rows(
        "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 ORDER BY name COLLATE \"C\",value COLLATE \"C\"",
        ids[shared].clone(),
    )
    .await;
        for fact in [
            "isrc GBCEE0100112",
            "mbid b1a9c0e9-d987-4042-ae91-78d6a3267d69",
            "mbid_was dc2f9b64-2e3f-4a13-a89f-6a1bded55c6f",
            "artist Queen",
        ] {
            assert!(
                shared_facts.contains(&fact.to_owned()),
                "{fact}: {shared_facts:?}"
            );
        }
        assert_eq!(
            shared_facts
                .iter()
                .filter(|f| *f == "isrc GBCEE0100112")
                .count(),
            1,
            "{shared_facts:?}"
        );
        // The recording's links on services, keyed by it, and its facts.
        let links = rows(
        "SELECT uri||' '||coalesce(key,'-') FROM derived_link WHERE resource_id=$1 ORDER BY uri COLLATE \"C\"",
        ids[recording].clone(),
    )
    .await;
        assert!(
            links.contains(&format!("https://www.deezer.com/track/4329888262 {mbid}")),
            "{links:?}"
        );
        let facts = rows(
        "SELECT name FROM resource_fact WHERE resource_id=$1 AND source='musicbrainz_entity' ORDER BY name COLLATE \"C\"",
        ids[recording].clone(),
    )
    .await;
        for name in ["artist", "duration", "isrc", "mbid", "original_album"] {
            assert!(facts.contains(&name.to_owned()), "{name}: {facts:?}");
        }
        // One group: the recording's page, the single ISRC's page and the TIDAL track.
        let song = rows(group, ids[recording].clone()).await;
        assert_ne!(song, ["-"]);
        assert_eq!(rows(group, ids[single].clone()).await, song);
        assert_eq!(rows(group, ids[merged].clone()).await, song);
        assert_eq!(rows(group, ids[tidal].clone()).await, song);
        // The ISRC on the recording and its remaster keys the recording: its page joins too.
        assert_eq!(rows(group, ids[shared].clone()).await, song);
        // The artist's page joins the TIDAL artist MusicBrainz lists.
        let band = rows(group, ids[artist].clone()).await;
        assert_ne!(band, ["-"]);
        assert_eq!(rows(group, ids[tidal_artist].clone()).await, band);
    }
    if event_pages {
        // The concert keys the artist MusicBrainz relates its performer's Songkick page to (the
        // page's own structured data; a name alone is a fact), never joins the artist's group, and
        // is the artist's event by key.
        assert_eq!(
            rows(
                "SELECT key||' '||source||' '||via FROM resource_key WHERE resource_id=$1",
                ids[concert].clone()
            )
            .await,
            ["mb:artist:a74b1b7f-71a5-4011-9441-d0b5e4122711 performers musicbrainz"]
        );
        assert_eq!(
        rows(
            "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 ORDER BY name COLLATE \"C\"",
            ids[concert].clone()
        )
        .await,
        [
            "performer Radiohead",
            "performer_mbid a74b1b7f-71a5-4011-9441-d0b5e4122711"
        ]
    );
        assert_eq!(rows(group, ids[concert].clone()).await, ["-"]);
        // Only a page on the service of the link it names keys the artist (the Songkick concert
        // above): any other page chose the identity, whatever MusicBrainz relates it to, so it is a
        // fact. A page naming an artist's Songkick and MusicBrainz pages, and a Bandsintown event
        // naming a Songkick artist, key nothing.
        let any_key = "SELECT key FROM resource_key WHERE resource_id=$1";
        let retrying =
        "SELECT coalesce(last_error,'-') FROM also_on_dirty WHERE resource_id=$1 AND attempts>0";
        // A busy MusicBrainz fails the run of a page that owns the link it is busy on, whatever
        // else the page names (the festival names another act by its MusicBrainz page), so it
        // retries in minutes and then records all together; recording only what was found would
        // leave the busy act's key out until the next run, a month away. The festival, which had no
        // rows, has none: no key from any source and no fact. (The busy concert keeps the key it
        // had, and both retry: below.)
        assert!(rows(any_key, ids[festival].clone()).await.is_empty());
        assert!(rows(
            "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1",
            ids[festival].clone()
        )
        .await
        .is_empty());
        // The page that came from elsewhere, or doesn't say where it came from, is no service's
        // either; a redirect within Songkick is still Songkick's.
        assert_eq!(
            rows(
                "SELECT key||' '||via FROM resource_key WHERE resource_id=$1",
                ids[moved].clone()
            )
            .await,
            ["mb:artist:a74b1b7f-71a5-4011-9441-d0b5e4122711 musicbrainz"]
        );
        // A key the rule no longer allows goes even when MusicBrainz is busy: the page owns none of
        // its performers' links, so its run records what it says without MusicBrainz; the busy
        // concert, Songkick's own, keeps its rows until MusicBrainz answers.
        assert!(rows(any_key, ids[revoked].clone()).await.is_empty());
        assert_eq!(
        rows(
            "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 ORDER BY name COLLATE \"C\"",
            ids[revoked].clone()
        )
        .await,
        [
            "performer Someone",
            "performer_link https://www.songkick.com/artists/503503"
        ]
    );
        assert_eq!(
            rows(any_key, ids[busy].clone()).await,
            ["mb:artist:a74b1b7f-71a5-4011-9441-d0b5e4122711"]
        );
        for page in [hostile, elsewhere, redirected, unrecorded, legacy] {
            assert!(rows(any_key, ids[page].clone()).await.is_empty(), "{page}");
            assert_eq!(
            rows(
                "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 ORDER BY name COLLATE \"C\"",
                ids[page].clone()
            )
            .await,
            [
                "performer Radiohead",
                "performer_mbid a74b1b7f-71a5-4011-9441-d0b5e4122711"
            ],
            "{page}"
        );
            assert!(rows(retrying, ids[page].clone()).await.is_empty(), "{page}");
        }
        assert!(rows(any_key, ids[vouched].clone()).await.is_empty());
        // An answer over its cap fails the run as any failed request does: nothing is recorded (the
        // previous rows would stay) and the run retries later.
        assert!(rows(any_key, ids[over_cap].clone()).await.is_empty());
        assert!(rows(
            "SELECT name FROM resource_fact WHERE resource_id=$1",
            ids[over_cap].clone()
        )
        .await
        .is_empty());
        assert!(!rows(retrying, ids[over_cap].clone()).await.is_empty());
        assert!(
            rows(retrying, ids[vouched].clone())
                .await
                .iter()
                .any(|e| e.contains("musicbrainz_busy")),
            "a claimed MBID waits for the busy lookup"
        );
        // Both failed runs are queued again with MusicBrainz's busy answer.
        for page in [busy, festival] {
            assert!(
                rows(retrying, ids[page].clone())
                    .await
                    .iter()
                    .any(|e| e.contains("musicbrainz_busy")),
                "{page} retries"
            );
        }
        // A busy batch fails the run as a single link's busy answer does, and nothing asks again
        // link by link: the page's key waits for the retry with the others.
        let all_keys = "SELECT key FROM resource_key WHERE resource_id=$1";
        assert!(rows(all_keys, ids[busy_batch].clone()).await.is_empty());
        assert!(
            rows(retrying, ids[busy_batch].clone())
                .await
                .iter()
                .any(|e| e.contains("musicbrainz_busy")),
            "a busy batch is retried"
        );
        // An incomplete answer is what it says: Radiohead is keyed, 666666 is unknown this run.
        assert_eq!(
            rows(all_keys, ids[incomplete].clone()).await,
            ["mb:artist:a74b1b7f-71a5-4011-9441-d0b5e4122711"]
        );
        assert!(rows(
            "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1",
            ids[incomplete].clone()
        )
        .await
        .contains(&"performer_link https://www.songkick.com/artists/666666".to_owned()));
        {
            // One request each, the batch: no link asked alone.
            let seen = t.seen.lock().unwrap().clone();
            for link in ["artists%2F777777", "artists%2F555555", "artists%2F666666"] {
                let alone: Vec<&String> = seen
                    .iter()
                    .filter(|s| s.contains("/ws/2/url?") && s.contains(link))
                    .filter(|s| s.matches("resource=").count() == 1)
                    .collect();
                assert!(alone.is_empty(), "{link} asked alone: {alone:?}");
            }
        }
        // Its run failed as a whole: nothing recorded yet, the retry will.
        assert!(rows(
            "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1",
            ids[busy].clone()
        )
        .await
        .is_empty());
        // The line-up's three links went in one request; only the known act is keyed, the others
        // keep their link as a fact.
        assert_eq!(
            rows(
                "SELECT key FROM resource_key WHERE resource_id=$1",
                ids[lineup].clone()
            )
            .await,
            ["mb:artist:a74b1b7f-71a5-4011-9441-d0b5e4122711"]
        );
        let lineup_facts = rows(
        "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 ORDER BY name COLLATE \"C\",value COLLATE \"C\"",
        ids[lineup].clone(),
    )
    .await;
        assert!(
            lineup_facts
                .contains(&"performer_link https://www.songkick.com/artists/999999".to_owned())
                && !lineup_facts.iter().any(|f| f.ends_with("/253846")),
            "{lineup_facts:?}"
        );
        {
            let seen = t.seen.lock().unwrap().clone();
            let batched: Vec<&String> = seen
                .iter()
                .filter(|s| s.contains("/ws/2/url?") && s.contains("artists%2F999999"))
                .collect();
            assert_eq!(batched.len(), 1, "{seen:?}");
            assert_eq!(batched[0].matches("resource=").count(), 3, "{batched:?}");
        }
        assert!(
            rows(retrying, ids[busy].clone())
                .await
                .iter()
                .any(|e| e.contains("musicbrainz_busy")),
            "the busy lookup is retried"
        );
        {
            use tower::ServiceExt;
            sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES($1,repeat('b',52),'tag','/pub/test/tags/'||$1,'gig',now())")
            .bind(&ids[concert])
            .execute(&pool)
            .await
            .unwrap();
            // `from=now` reads the API's clock: pin it before the concert (2027-05-03), so the
            // concert stays upcoming whatever the date.
            let mut state = AppState::new(pool.clone(), Config::default()).unwrap();
            let before: chrono::DateTime<chrono::Utc> = "2027-01-01T00:00:00Z".parse().unwrap();
            state.clock = Some(std::sync::Arc::new(move || before));
            let app = api::router(state);
            let mut request = axum::http::Request::builder()
            .uri(
                "/v1/search?key=mbid:a74b1b7f-71a5-4011-9441-d0b5e4122711&type=MusicEvent&from=now",
            )
            .body(axum::body::Body::empty())
            .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
            ));
            let response = app.oneshot(request).await.unwrap();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            let found: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let hits: Vec<&str> = found["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["id"].as_str().unwrap())
                .collect();
            assert_eq!(hits, [ids[concert].as_str()], "{found}");
        }
    }
    // One read of the recording serves its page and the ISRC's.
    if entity_pages {
        let seen = t.seen.lock().unwrap().clone();
        let reads = seen
            .iter()
            .filter(|s| s.contains("/ws/2/recording/b1a9c0e9"))
            .count();
        assert_eq!(reads, 1, "{seen:?}");
    }
}

/// A MusicBrainz page's card comes from the entity MusicBrainz serves, the same read the hub's
/// source makes: the recording's title, artist credit and length; an artist's type; an ISRC's
/// page is its one recording's card, or the ISRC's own when two recordings have it. (What its
/// Wikidata item adds is `tests/music_enrichment.rs`'s.)
#[tokio::test]
async fn a_musicbrainz_page_card_comes_from_the_entity() {
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let web = pinakes_core::resolver::web::WebResolver {
        oembed_policy: Default::default(),
        cards: None,
        events: None,
        egress: egress(t.clone()),
        config: pinakes_core::config::ResolverConfig {
            music_enrichment: false,
            ..Default::default()
        },
    };
    let card = |uri: &'static str| {
        let web = &web;
        async move {
            web.resolve_with_policy(uri, Default::default())
                .await
                .unwrap()
        }
    };
    let song = card("https://musicbrainz.org/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69").await;
    assert_eq!(
        (
            song.type_name.as_str(),
            song.name.as_deref(),
            song.site.as_str()
        ),
        ("MusicRecording", Some("Bohemian Rhapsody"), "MusicBrainz")
    );
    assert_eq!(song.description.as_deref(), Some("Queen · 5:55"));
    let band = card("https://musicbrainz.org/artist/a74b1b7f-71a5-4011-9441-d0b5e4122711").await;
    assert_eq!(
        (band.type_name.as_str(), band.name.as_deref()),
        ("MusicGroup", Some("Radiohead"))
    );
    let isrc = card("https://musicbrainz.org/isrc/GBUM71029604").await;
    assert_eq!(isrc.name.as_deref(), Some("Bohemian Rhapsody"));
    assert_eq!(isrc.url, "https://musicbrainz.org/isrc/GBUM71029604");
    assert!(isrc.attributes.contains_key("duration"));
    // Two recordings that agree (the album version and its remaster) are one: the card of the
    // one with the plainest title, which states no length of its own (the source states the
    // standing recording's). Two that disagree keep the ISRC's own card.
    let shared = card("https://musicbrainz.org/isrc/GBCEE0100112").await;
    assert_eq!(shared.name.as_deref(), Some("Bohemian Rhapsody"));
    assert_eq!(shared.attributes.get("duration"), None);
    let disagreeing = card("https://musicbrainz.org/isrc/ZZDIS2600001").await;
    assert_eq!(disagreeing.name.as_deref(), Some("ISRC ZZDIS2600001"));
    // No page was read: MusicBrainz's web service only.
    let seen = t.seen.lock().unwrap().clone();
    assert!(
        seen.iter().all(|s| s.starts_with("musicbrainz.org/ws/2/")),
        "{seen:?}"
    );
}

/// An answer over its hub's cap is no answer: a MusicBrainz page's, a Wikidata item's and a
/// Wikipedia article's sources record only the key their own service proves and don't retry (asking again would read the same
/// megabytes), and the MusicBrainz card is read from the page, the second time too, from the
/// failure cache.
#[sqlx::test(migrations = "../../migrations")]
async fn an_entity_over_the_cap_is_no_answer(pool: sqlx::PgPool) {
    let uri = format!("https://musicbrainz.org/artist/{BIG_BAND}");
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let e = egress(t.clone());
    let web = pinakes_core::resolver::web::WebResolver {
        oembed_policy: Default::default(),
        cards: None,
        events: None,
        egress: e.clone(),
        config: Default::default(),
    };
    for _ in 0..2 {
        let card = web
            .resolve_with_policy(&uri, Default::default())
            .await
            .expect("the page is read instead");
        assert_eq!(card.name.as_deref(), Some("Big Band"));
    }
    let item = "https://www.wikidata.org/wiki/Q999999999";
    let article = "https://en.wikipedia.org/wiki/Big_Country";
    let mut ids = vec![];
    for page in [uri.as_str(), item, article] {
        let id = store::ensure_resource(&pool, page).await.unwrap();
        let mut d = ResourceMeta::new(page, "web", 86400);
        d.set_type("MusicGroup");
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    let cx = also_on::Context {
        egress: e,
        config: Arc::new(Config::default()),
    };
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    // Each page's own source is the one that answers over the cap: a page is checked when the
    // build has its source.
    for (id, own, source) in [
        (
            &ids[0],
            format!("mb:artist:{BIG_BAND}"),
            "musicbrainz_entity",
        ),
        (&ids[1], "wikidata:Q999999999".to_owned(), "wikidata_item"),
        // The article's own Wikipedia named the item: that key stays.
        (&ids[2], "wikidata:Q999999999".to_owned(), "wikipedia"),
    ] {
        if !needs_also_on(&[source]) {
            continue;
        }
        let keys: Vec<String> = sqlx::query_scalar(
            "SELECT key FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\"",
        )
        .bind(id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(keys, [own]);
        let retrying: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM also_on_dirty WHERE resource_id=$1 AND attempts>0",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(retrying, 0);
    }
    // The record was asked once: the card's second read and the source's came from the cache.
    let seen = t.seen.lock().unwrap().clone();
    let asked = seen
        .iter()
        .filter(|s| s.starts_with("musicbrainz.org/ws/2/artist/"))
        .count();
    assert_eq!(asked, 1, "{seen:?}");
}

/// An album MusicBrainz does not relate by URL (HYDRA 3D on TIDAL) takes the release carrying
/// its barcode key (TIDAL's own, stored by an earlier run): the release's keys, facts and links.
/// A barcode MusicBrainz has no release for (Dracula's, on an album URL it does not know
/// either) asks once, in both spellings, and finds nothing.
#[sqlx::test(migrations = "../../migrations")]
async fn an_album_s_barcode_key_finds_its_musicbrainz_release(pool: sqlx::PgPool) {
    if !needs_also_on(&["musicbrainz"]) {
        return;
    }
    let mut ids = vec![];
    for (uri, upc) in [
        ("https://tidal.com/album/199574241", "4018939306052"),
        ("https://tidal.com/album/1", "0196874054246"),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicAlbum");
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        sqlx::query("INSERT INTO resource_key(resource_id,key,source,via,expires_at) VALUES($1,$2,'tidal','tidal',now()+interval '30 days')")
            .bind(&id)
            .bind(format!("upc:{upc}"))
            .execute(&pool)
            .await
            .unwrap();
        ids.push(id);
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("INSERT INTO also_on_dirty(resource_id) SELECT id FROM resource ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let seen = t.seen.lock().unwrap().clone();
    let searches: Vec<&String> = seen
        .iter()
        .filter(|s| s.contains("/ws/2/release?") && s.contains("barcode"))
        .collect();
    assert_eq!(searches.len(), 2, "{seen:?}");
    assert!(
        searches
            .iter()
            .any(|s| s.contains("0196874054246") && s.contains("196874054246")),
        "a UPC-A is asked for in both spellings: {searches:?}"
    );
    let keys = |id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT key||' '||source FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\"",
            )
            .bind(id)
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    let hydra = keys(ids[0].clone()).await;
    assert!(
        hydra.contains(&"mb:release:70477949-9da4-4fb3-ba60-268ff6f3a62c musicbrainz".to_owned()),
        "{hydra:?}"
    );
    let links: Vec<String> = sqlx::query_scalar(
        "SELECT uri||' '||via FROM derived_link WHERE resource_id=$1 AND source='musicbrainz' ORDER BY uri COLLATE \"C\"",
    )
    .bind(&ids[0])
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        links,
        [
            "https://open.spotify.com/album/1H53Pttq5tlzNKlASwhHVE musicbrainz",
            "https://www.deezer.com/album/14301054 musicbrainz",
        ]
    );
    let dracula = keys(ids[1].clone()).await;
    assert_eq!(dracula, ["upc:0196874054246 tidal"], "{dracula:?}");
}

/// A barcode the `musicbrainz` source keyed itself (from a release it once found by URL) never
/// finds that release again once the URL relation is gone: an editor's removal stands.
#[sqlx::test(migrations = "../../migrations")]
async fn musicbrainz_s_own_barcode_never_re_finds_its_release(pool: sqlx::PgPool) {
    if !needs_also_on(&["musicbrainz"]) {
        return;
    }
    let uri = "https://tidal.com/album/199574241";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    let mut d = ResourceMeta::new(uri, "jsonld", 86400);
    d.set_type("MusicAlbum");
    store::save_document(&pool, &id, 0, &d).await.unwrap();
    // The only barcode is the one MusicBrainz's earlier run stored, with its release key.
    for key in [
        "upc:4018939306052",
        "mb:release:70477949-9da4-4fb3-ba60-268ff6f3a62c",
    ] {
        sqlx::query("INSERT INTO resource_key(resource_id,key,source,via,expires_at) VALUES($1,$2,'musicbrainz','musicbrainz',now()+interval '30 days')")
            .bind(&id)
            .bind(key)
            .execute(&pool)
            .await
            .unwrap();
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("INSERT INTO also_on_dirty(resource_id) VALUES($1) ON CONFLICT(resource_id) DO UPDATE SET next_attempt_at=now()")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let seen = t.seen.lock().unwrap().clone();
    assert!(
        !seen.iter().any(|s| s.contains("barcode")),
        "no barcode search: {seen:?}"
    );
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM resource_key WHERE resource_id=$1 AND source='musicbrainz'",
    )
    .bind(&id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(keys.is_empty(), "{keys:?}");
}

/// Discogs joins exactly and at its level: master 21491 is OK Computer's release group (so it
/// joins the Spotify album), artist 3840 is Radiohead (as is the TIDAL artist page), and release
/// 83182 is one edition: its own release and barcode, never the release group.
#[sqlx::test(migrations = "../../migrations")]
async fn discogs_joins_at_its_level(pool: sqlx::PgPool) {
    if !needs_also_on(&["discogs", "musicbrainz"]) {
        return;
    }
    let links = [
        (
            "https://www.discogs.com/master/21491-Radiohead-OK-Computer",
            "MusicAlbum",
        ),
        (
            "https://open.spotify.com/album/6dVIqQ8qmQ5GBnJ9shOYGE",
            "MusicAlbum",
        ),
        (
            "https://www.discogs.com/artist/3840-Radiohead",
            "MusicGroup",
        ),
        ("https://tidal.com/artist/64518", "MusicGroup"),
        ("https://www.discogs.com/release/83182", "MusicAlbum"),
    ];
    let mut ids = vec![];
    for (uri, kind) in links {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "discogs", 86400);
        d.set_type(kind);
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        // A slugged spelling is an alias of the canonical link.
        let root: Option<String> =
            sqlx::query_scalar("SELECT root_id FROM resource_alias WHERE alias_id=$1")
                .bind(&id)
                .fetch_optional(&pool)
                .await
                .unwrap();
        ids.push(root.unwrap_or(id));
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    common::drain_groups(&pool, &Default::default()).await;
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let keys =
        "SELECT key||' '||source FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\"";
    assert_eq!(
        rows(keys, ids[0].clone()).await,
        [
            "discogs:master:21491 discogs",
            "mb:release-group:b1392450-e666-3926-a536-22c65f834433 musicbrainz"
        ]
    );
    assert_eq!(
        rows(keys, ids[2].clone()).await,
        [
            "discogs:artist:3840 discogs",
            "mb:artist:a74b1b7f-71a5-4011-9441-d0b5e4122711 musicbrainz"
        ]
    );
    assert_eq!(
        rows(keys, ids[4].clone()).await,
        [
            "discogs:release:83182 discogs",
            "mb:release:425d8db9-88a3-31e2-bd23-b1a967626dd5 musicbrainz",
            // MusicBrainz names the barcode first; Discogs' own record agrees.
            "upc:0724385522925 musicbrainz"
        ]
    );
    let group = "SELECT coalesce(group_id,'-') FROM group_unit WHERE resource_id=$1";
    let album = rows(group, ids[0].clone()).await;
    assert_ne!(album, ["-"]);
    assert_eq!(rows(group, ids[1].clone()).await, album);
    let artist = rows(group, ids[2].clone()).await;
    assert_ne!(artist, ["-"]);
    assert_eq!(rows(group, ids[3].clone()).await, artist);
    assert_ne!(
        rows(group, ids[4].clone()).await,
        album,
        "an edition is not the album"
    );
    // The master's release group names no service pages; the one Wikidata item MusicBrainz
    // relates it to (Q202996, naming this release group back) names the album's, keyed by the
    // release group so a tagged one joins.
    let album_pages =
        "SELECT site||' '||uri||' '||coalesce(key,'-') FROM derived_link WHERE resource_id=$1 AND source='musicbrainz' ORDER BY site COLLATE \"C\"";
    assert_eq!(
        rows(album_pages, ids[0].clone()).await,
        [
            "Apple Music https://music.apple.com/album/1097861387",
            "Deezer https://www.deezer.com/album/14879699",
            "Qobuz https://open.qobuz.com/album/0634904078164",
            "Spotify https://open.spotify.com/album/2fGCAYUMssLKiUAoNdxGLx",
            "TIDAL https://tidal.com/album/58990510",
            "YouTube https://www.youtube.com/playlist?list=OLAK5uy_nEGbRK3IZ018QZqnVmZtq-0k-vtJdysnA"
        ]
        .map(|l| format!("{l} mb:release-group:b1392450-e666-3926-a536-22c65f834433"))
    );
    // The Spotify album's MusicBrainz release names its own Discogs release (release ↔ release),
    // the TIDAL artist's MusicBrainz artist the Discogs artist.
    let derived = "SELECT uri FROM derived_link WHERE resource_id=$1 AND uri LIKE '%discogs%'";
    assert_eq!(
        rows(derived, ids[1].clone()).await,
        ["https://www.discogs.com/release/11993641"]
    );
    assert_eq!(
        rows(derived, ids[3].clone()).await,
        ["https://www.discogs.com/artist/3840"]
    );
    // A master and an artist need no request to Discogs; the release one.
    let asked: Vec<String> = t.seen.lock().unwrap().clone();
    let discogs: Vec<&String> = asked
        .iter()
        .filter(|a| a.starts_with("api.discogs.com/"))
        .collect();
    assert_eq!(discogs, ["api.discogs.com/releases/83182?"]);
}

/// A Discogs release MusicBrainz relates to releases of different release groups is ambiguous:
/// the MusicBrainz source records nothing for it, not the first release's group.
#[sqlx::test(migrations = "../../migrations")]
async fn a_discogs_release_of_two_release_groups_joins_nothing(pool: sqlx::PgPool) {
    if !needs_also_on(&["musicbrainz", "discogs"]) {
        return;
    }
    let uri = "https://www.discogs.com/release/1";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    let mut d = ResourceMeta::new(uri, "discogs", 86400);
    d.set_type("MusicAlbum");
    store::save_document(&pool, &id, 0, &d).await.unwrap();
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    let sources: Vec<Arc<dyn also_on::Source>> = also_on::registry()
        .into_iter()
        .filter(|s| s.id() == "musicbrainz")
        .collect();
    also_on::drain(&pool, &cx, &sources, 100).await.unwrap();
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM resource_key WHERE resource_id=$1)+(SELECT count(*) FROM derived_link WHERE resource_id=$1)+(SELECT count(*) FROM resource_fact WHERE resource_id=$1)",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 0);
    // Both releases were read.
    let seen = t.seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(|s| s.contains("/ws/2/release/132919b9")),
        "{seen:?}"
    );
}

/// An ISRC MusicBrainz gives to two recordings names the one the track's length picks. A TIDAL
/// page of 3:34 keys the 3:33 recording and one of 3:00 the 2:59 recording (each by its MBID,
/// the ISRC a fact); one of 3:16 keys neither; Deezer's own record of a 214 s track decides the
/// same way. The `musicbrainz` source follows the page's pick too.
#[sqlx::test(migrations = "../../migrations")]
async fn a_shared_isrc_names_the_recording_the_tracks_length_picks(pool: sqlx::PgPool) {
    if !needs_also_on(&["service", "musicbrainz"]) {
        return;
    }
    let album = "mb:recording:8f3471b5-7e6a-48da-86a9-c1c07a0f47ae";
    let edit = "mb:recording:e00ebb77-541e-41f3-86ba-a90530414922";
    let mut ids = vec![];
    for (uri, duration) in [
        ("https://tidal.com/track/491206012", "PT3M34S"),
        ("https://tidal.com/track/491206013", "PT3M"),
        ("https://tidal.com/track/491206014", "PT3M16S"),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicRecording");
        d.name = Some("Never Gonna Give You Up".into());
        d.attributes.insert("isrc".into(), "GBARL9300135".into());
        d.attributes.insert("artist".into(), "Rick Astley".into());
        d.attributes.insert("duration".into(), duration.into());
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.push(id);
    }
    // Deezer's own record of its track is the deezer source's.
    let deezer = "https://www.deezer.com/track/3750996073";
    let mut deezer_id = None;
    if has_also_on(&["deezer"]) {
        let id = store::ensure_resource(&pool, deezer).await.unwrap();
        let mut d = ResourceMeta::new(deezer, "jsonld", 86400);
        d.set_type("MusicRecording");
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        deezer_id = Some(id);
    }
    // The edit's own MusicBrainz page, and a track MusicBrainz relates to the edit by URL whose
    // page states no ISRC: both read the edit's record, which lists the shared ISRC.
    let mut of_the_edit = vec![];
    for uri in [
        "https://musicbrainz.org/recording/e00ebb77-541e-41f3-86ba-a90530414922",
        "https://tidal.com/track/491206015",
    ] {
        // The page is read by its own source.
        if uri.starts_with("https://musicbrainz.org/") && !has_also_on(&["musicbrainz_entity"]) {
            continue;
        }
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicRecording");
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        of_the_edit.push(id);
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let mut config = Config::default();
    if deezer_id.is_some() {
        config.also_on.sources.insert(
            "deezer".into(),
            also_on::SourceOptions {
                enabled: Some(true),
                ..Default::default()
            },
        );
    }
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(config),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let keys = "SELECT key||' '||source||' '||via FROM resource_key WHERE resource_id=$1 ORDER BY key COLLATE \"C\",source";
    let facts = "SELECT name||' '||value FROM resource_fact WHERE resource_id=$1 AND name='isrc'";
    // The page's pick is the key (one row per key: the `service` source records it first); the
    // `musicbrainz` source followed the same pick, and the shared ISRC stays a fact there too.
    let long = rows(keys, ids[0].clone()).await;
    assert_eq!(long, [format!("{album} service tidal")]);
    let short = rows(keys, ids[1].clone()).await;
    assert_eq!(short, [format!("{edit} service tidal")]);
    // So Deezer is never asked for the shared ISRC on the 3:00 track's behalf: it would answer
    // with its 3:34 track (the album recording's).
    let deezer_links = "SELECT uri FROM derived_link WHERE resource_id=$1 AND source='deezer'";
    assert!(rows(deezer_links, ids[1].clone()).await.is_empty());
    // Neither recording is within 3 s of 3:16: the ISRC stays a fact, and MusicBrainz relates
    // the URL to nothing.
    let between = rows(keys, ids[2].clone()).await;
    assert!(
        !between
            .iter()
            .any(|k| k.ends_with("service tidal") || k.ends_with("musicbrainz musicbrainz")),
        "{between:?}"
    );
    for id in &ids {
        assert_eq!(rows(facts, id.clone()).await, ["isrc GBARL9300135"]);
    }
    // The recording's own record lists the shared ISRC as well: on its page and on a link
    // MusicBrainz relates to it, the recording is the key and the ISRC a fact, so Deezer is not
    // asked by the ISRC for either.
    for id in &of_the_edit {
        let recorded = rows(keys, id.clone()).await;
        assert!(recorded.iter().any(|k| k.starts_with(edit)), "{recorded:?}");
        assert!(
            !recorded.iter().any(|k| k.starts_with("isrc:")),
            "{recorded:?}"
        );
        assert_eq!(rows(facts, id.clone()).await, ["isrc GBARL9300135"]);
        assert!(rows(deezer_links, id.clone()).await.is_empty());
    }
    if let Some(deezer_id) = deezer_id {
        let own = rows(keys, deezer_id.clone()).await;
        assert!(own.contains(&format!("{album} deezer deezer")), "{own:?}");
        assert!(!own.iter().any(|k| k.starts_with("isrc:")), "{own:?}");
        assert_eq!(rows(facts, deezer_id).await, ["isrc GBARL9300135"]);
    }
}

/// The duration's pick as a rule of its own: one recording within the window, every other known
/// and outside it. The window is 3 s to the millisecond, either side.
#[test]
fn a_duration_picks_the_one_recording_within_the_window() {
    let r = |mbid: &str, ms: Option<u64>| musicbrainz::IsrcRecording {
        mbid: mbid.into(),
        length_ms: ms,
    };
    let (a, b) = (r("a", Some(212_946)), r("b", Some(178_933)));
    let pick = |rs: &[musicbrainz::IsrcRecording], secs: Option<i64>| {
        pinakes_core::music_sources::picked(rs, secs)
    };
    assert_eq!(
        pick(&[a.clone(), b.clone()], Some(214)).as_deref(),
        Some("a")
    );
    assert_eq!(
        pick(&[a.clone(), b.clone()], Some(180)).as_deref(),
        Some("b")
    );
    assert_eq!(pick(&[a.clone(), b.clone()], Some(196)), None);
    assert_eq!(pick(&[a.clone(), b.clone()], None), None);
    // A recording without a length could be the one: no decision.
    assert_eq!(pick(&[a.clone(), r("c", None)], Some(214)), None);
    // Two within the window: no decision.
    assert_eq!(pick(&[a.clone(), r("d", Some(211_000))], Some(213)), None);
    // The window's edge, against a duration of 200 s: a length 3,000 ms from it is picked, one
    // 3,001 ms from it is not.
    for (ms, within) in [
        (203_000, true),
        (203_001, false),
        (197_000, true),
        (196_999, false),
    ] {
        assert_eq!(
            pick(&[r("e", Some(ms)), b.clone()], Some(200)).as_deref(),
            within.then_some("e"),
            "{ms}"
        );
    }
}

/// The duplicate rules' edges: a chain whose lengths drift 2.5 s at each step (5 s end to end)
/// is no set, so its ISRC stays a fact; an ISRC a duplicate shares with a recording that
/// disagrees is a fact, never a key (an exact lookup by it could name that other recording's
/// track); a duration's pick that has a duplicate on another ISRC is keyed as the one standing
/// for both, by every source; two recordings exactly 3 s apart are one, two 3.001 s apart are
/// not.
#[sqlx::test(migrations = "../../migrations")]
async fn the_whole_set_agrees_and_only_its_own_isrcs_are_keys(pool: sqlx::PgPool) {
    use tower::ServiceExt;
    if !needs_also_on(&["service", "musicbrainz"]) {
        return;
    }
    let rec = |n: &str| format!("00000000-0000-4000-8000-0000000000{n}");
    let drift = "https://tidal.com/track/1000041";
    let stray = "https://tidal.com/track/1000051";
    let picked = "https://tidal.com/track/1000061";
    let edge = "https://tidal.com/track/1000081";
    let over = "https://tidal.com/track/1000083";
    let mut ids = std::collections::BTreeMap::new();
    for (uri, isrc, duration) in [
        (drift, "ZZDRF2600001", None),
        (stray, "ZZSTR2600001", None),
        (picked, "ZZPCK2600001", Some("PT3M20S")),
        (edge, "ZZEDG2600001", None),
        (over, "ZZOVR2600001", None),
    ] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicRecording");
        d.attributes.insert("isrc".into(), isrc.into());
        if let Some(duration) = duration {
            d.attributes.insert("duration".into(), duration.into());
        }
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        // Referenced, so search lists it.
        sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES($1,repeat('a',52),'tag','/pub/test/tags/'||$1,'music',now())")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        ids.insert(uri, id);
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let keys = "SELECT DISTINCT key FROM resource_key WHERE resource_id=$1 ORDER BY key";
    let facts =
        "SELECT DISTINCT name||' '||value FROM resource_fact WHERE resource_id=$1 ORDER BY 1";
    // The drifting chain: no recording and no ISRC key; the ISRC a fact.
    let drifted = rows(keys, ids[drift].clone()).await;
    assert!(drifted.is_empty(), "{drifted:?}");
    assert!(rows(facts, ids[drift].clone())
        .await
        .contains(&"isrc ZZDRF2600001".to_owned()));
    // The stray ISRC: …51 and …52 are one (…51 stands); ZZSTR2600002, which …52 shares with
    // …53 by another artist, is a fact, not a key.
    let strayed = rows(keys, ids[stray].clone()).await;
    assert_eq!(
        strayed,
        [
            "isrc:ZZSTR2600001".to_owned(),
            format!("mb:recording:{}", rec("51"))
        ],
        "{strayed:?}"
    );
    assert!(rows(facts, ids[stray].clone())
        .await
        .contains(&"isrc ZZSTR2600002".to_owned()));
    // The window's edge. Lengths 3,000 ms apart agree: …81 stands for both and the ISRC is a
    // key. Lengths 3,001 ms apart do not: no recording and no ISRC key, the ISRC a fact.
    assert_eq!(
        rows(keys, ids[edge].clone()).await,
        [
            "isrc:ZZEDG2600001".to_owned(),
            format!("mb:recording:{}", rec("81"))
        ]
    );
    let apart = rows(keys, ids[over].clone()).await;
    assert!(apart.is_empty(), "{apart:?}");
    assert!(rows(facts, ids[over].clone())
        .await
        .contains(&"isrc ZZOVR2600001".to_owned()));
    // The duration's pick (…62) has a duplicate (…61) on another ISRC: every source keys …61,
    // and that other ISRC, which names …61 on its own, is a key too; the shared ISRC the
    // duration decided between stays a fact.
    assert_eq!(
        rows(keys, ids[picked].clone()).await,
        [
            "isrc:ZZPCK2600002".to_owned(),
            format!("mb:recording:{}", rec("61"))
        ]
    );
    assert!(rows(facts, ids[picked].clone())
        .await
        .contains(&"isrc ZZPCK2600001".to_owned()));
    // The pick itself is what MusicBrainz is read about: its own link, keyed by the standing
    // recording, and its MBID kept as `mbid_was`, so `key=mbid:` with the pick finds the track.
    assert_eq!(
        rows(
            "SELECT uri||' '||coalesce(key,'-') FROM derived_link WHERE resource_id=$1 AND source='musicbrainz'",
            ids[picked].clone()
        )
        .await,
        [format!(
            "https://www.deezer.com/track/6200062 mb:recording:{}",
            rec("61")
        )]
    );
    assert!(rows(facts, ids[picked].clone())
        .await
        .contains(&format!("mbid_was {}", rec("62"))));
    let app = api::router(AppState::new(pool.clone(), Config::default()).unwrap());
    let mut request = axum::http::Request::builder()
        .uri(format!("/v1/search?key=mbid:{}", rec("62")))
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let found: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        found["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == ids[picked].as_str()),
        "{found}"
    );
}

/// Wikidata's recording item, read alone (no other source keys the track): the MBID it names is
/// keyed as the recording that stands for its duplicates, and the MBID it replaced stays as
/// Wikidata's `mbid_was`, so `key=mbid:` with it still finds the track.
#[sqlx::test(migrations = "../../migrations")]
async fn wikidata_alone_keys_the_standing_recording_and_keeps_the_other(pool: sqlx::PgPool) {
    use tower::ServiceExt;
    if !needs_also_on(&["wikidata", "service", "musicbrainz", "musicbrainz_entity"]) {
        return;
    }
    let first = "4da0e503-0cef-4dd7-a5b7-b08bea3db145";
    let second = "6a5c430a-8035-4217-97ac-ffa395f55bf9";
    let tidal = "https://tidal.com/track/3524506";
    let id = store::ensure_resource(&pool, tidal).await.unwrap();
    let mut d = ResourceMeta::new(tidal, "jsonld", 86400);
    d.set_type("MusicRecording");
    store::save_document(&pool, &id, 0, &d).await.unwrap();
    sqlx::query("INSERT INTO reference(resource_id,author,kind,object_path,label,created_at) VALUES($1,repeat('a',52),'tag','/pub/test/tags/'||$1,'music',now())")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    let mut config = Config::default();
    for source in ["service", "musicbrainz", "musicbrainz_entity"] {
        config.also_on.sources.insert(
            source.into(),
            also_on::SourceOptions {
                enabled: Some(false),
                ..Default::default()
            },
        );
    }
    config.validate().unwrap();
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(config.clone()),
    };
    also_on::configure(&pool, &config).await.unwrap();
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let rows = |sql: &'static str| {
        let pool = pool.clone();
        let id = id.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        rows("SELECT key FROM resource_key WHERE resource_id=$1 AND source='wikidata' AND key LIKE 'mb:recording:%'").await,
        [format!("mb:recording:{first}")]
    );
    assert_eq!(
        rows("SELECT value FROM resource_fact WHERE resource_id=$1 AND source='wikidata' AND name='mbid_was'").await,
        [second]
    );
    let app = api::router(AppState::new(pool.clone(), config).unwrap());
    let mut request = axum::http::Request::builder()
        .uri(format!("/v1/search?key=mbid:{second}"))
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.2:1234".parse::<SocketAddr>().unwrap(),
    ));
    let response = app.oneshot(request).await.unwrap();
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let found: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        found["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == id.as_str()),
        "{found}"
    );
}

/// Sources that key different recordings for one resource truly disagree: the record-time check
/// only observes it. Both keys are kept, the resource joins no recording group (a group holds
/// one), and the run is counted.
#[sqlx::test(migrations = "../../migrations")]
async fn disagreeing_recording_keys_are_kept_and_counted(pool: sqlx::PgPool) {
    let a = "00000000-0000-4000-8000-0000000000e1";
    let b = "00000000-0000-4000-8000-0000000000e2";
    let uri = "https://tidal.com/track/1000099";
    let id = store::ensure_resource(&pool, uri).await.unwrap();
    let mut d = ResourceMeta::new(uri, "jsonld", 86400);
    d.set_type("MusicRecording");
    store::save_document(&pool, &id, 0, &d).await.unwrap();
    let other = "https://musicbrainz.org/recording/00000000-0000-4000-8000-0000000000e1";
    let other_id = store::ensure_resource(&pool, other).await.unwrap();
    let mut d = ResourceMeta::new(other, "jsonld", 86400);
    d.set_type("MusicRecording");
    store::save_document(&pool, &other_id, 0, &d).await.unwrap();
    let config = Config::default();
    let key = |mbid: &str, via: &str| also_on::Key {
        key: format!("mb:recording:{mbid}"),
        via: via.into(),
    };
    let found = |k: also_on::Key| also_on::Found {
        keys: vec![k],
        ..Default::default()
    };
    let ttl = std::time::Duration::from_secs(86_400);
    also_on::record(
        &pool,
        &other_id,
        "conflict_probe",
        found(key(a, "musicbrainz")),
        ttl,
        &config.also_on,
    )
    .await
    .unwrap();
    also_on::record(
        &pool,
        &id,
        "conflict_probe",
        found(key(a, "musicbrainz")),
        ttl,
        &config.also_on,
    )
    .await
    .unwrap();
    let counted = || {
        pinakes_core::telemetry::Metrics::new()
            .unwrap()
            .encode()
            .unwrap()
            .lines()
            .find(|l| {
                l.starts_with("pinakes_also_on_recording_key_conflicts_total{")
                    && l.contains("source=\"conflict_probe_2\"")
            })
            .and_then(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
            .unwrap_or(0)
    };
    assert_eq!(counted(), 0);
    also_on::record(
        &pool,
        &id,
        "conflict_probe_2",
        found(key(b, "wikidata")),
        ttl,
        &config.also_on,
    )
    .await
    .unwrap();
    assert_eq!(counted(), 1);
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM resource_key WHERE resource_id=$1 AND key LIKE 'mb:recording:%' ORDER BY key",
    )
    .bind(&id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        keys,
        [format!("mb:recording:{a}"), format!("mb:recording:{b}")]
    );
    common::drain_groups(&pool, &Default::default()).await;
    let group: Vec<String> =
        sqlx::query_scalar("SELECT coalesce(group_id,'-') FROM group_unit WHERE resource_id=$1")
            .bind(&id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(group, ["-"]);
}

/// A read a run makes besides the subject's own, over MusicBrainz's cap, settles nothing and
/// empties no run: a track MusicBrainz relates to a recording whose ISRC it shares with a
/// recording over the cap, and whose original-album read is over the cap too, keeps its own MBID
/// and that recording's links (no album fact); a
/// track whose Wikidata item names a recording over the cap keeps Wikidata's own key (the raw
/// P4404 MBID).
#[sqlx::test(migrations = "../../migrations")]
async fn a_secondary_read_over_the_cap_settles_nothing(pool: sqlx::PgPool) {
    if !needs_also_on(&["musicbrainz", "wikidata"]) {
        return;
    }
    let related = "https://tidal.com/track/1000071";
    let wikidata = "https://tidal.com/track/1000072";
    let mut ids = std::collections::BTreeMap::new();
    for uri in [related, wikidata] {
        let id = store::ensure_resource(&pool, uri).await.unwrap();
        let mut d = ResourceMeta::new(uri, "jsonld", 86400);
        d.set_type("MusicRecording");
        store::save_document(&pool, &id, 0, &d).await.unwrap();
        ids.insert(uri, id);
    }
    let t = Arc::new(Recorded {
        seen: Mutex::default(),
    });
    let cx = also_on::Context {
        egress: egress(t.clone()),
        config: Arc::new(Config::default()),
    };
    sqlx::query("UPDATE also_on_dirty SET next_attempt_at=now()")
        .execute(&pool)
        .await
        .unwrap();
    also_on::drain(&pool, &cx, &also_on::registry(), 100)
        .await
        .unwrap();
    let rows = |sql: &'static str, id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .bind(id)
                .fetch_all(&pool)
                .await
                .unwrap()
        }
    };
    let own = "mb:recording:00000000-0000-4000-8000-000000000071";
    assert_eq!(
        rows(
            "SELECT key FROM resource_key WHERE resource_id=$1 AND source='musicbrainz' AND key LIKE 'mb:recording:%'",
            ids[related].clone()
        )
        .await,
        [own]
    );
    assert_eq!(
        rows(
            "SELECT uri||' '||coalesce(key,'-') FROM derived_link WHERE resource_id=$1 AND source='musicbrainz'",
            ids[related].clone()
        )
        .await,
        [format!("https://www.deezer.com/track/7100071 {own}")]
    );
    assert!(t.seen.lock().unwrap().iter().any(|u| u.starts_with(
        "musicbrainz.org/ws/2/release?recording=00000000-0000-4000-8000-000000000071"
    )));
    assert_eq!(
        rows(
            "SELECT name FROM resource_fact WHERE resource_id=$1 AND source='musicbrainz' AND name='original_album'",
            ids[related].clone()
        )
        .await,
        Vec::<String>::new()
    );
    assert_eq!(
        rows(
            "SELECT key FROM resource_key WHERE resource_id=$1 AND source='wikidata' AND key LIKE 'mb:recording:%'",
            ids[wikidata].clone()
        )
        .await,
        [format!("mb:recording:{BIG_RECORDING}")]
    );
}
