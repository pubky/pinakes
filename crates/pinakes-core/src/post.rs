//! The `post` object on a social post's card (docs/api.md, Post): what a client needs to draw the
//! post the way its network's own embed shows it (author, text with its links, photos and videos,
//! the quoted post, counts), read by the post's source from what the network answered. Every image
//! and video is named by its URL on the network's servers; Pinakes fetches none of them.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The most bytes of a post's text kept: a whole post on every network Pinakes reads but a long
/// one (X's longer posts, a Mastodon server with a higher limit), whose text ends with `…`.
pub const TEXT_CAP: usize = 1500;
/// The most bytes of a quoted post's text kept.
pub const QUOTED_TEXT_CAP: usize = 600;
/// The most photos and videos a post keeps: what the networks show in one post's grid.
pub const MEDIA_CAP: usize = 4;
/// The most entities (links, mentions, hashtags) a post's text keeps.
pub const ENTITIES_CAP: usize = 32;
const URL_CAP: usize = 2048;
const NAME_CAP: usize = 256;
const ALT_CAP: usize = 500;
const WARNING_CAP: usize = 512;

/// One post as its network shows it. `network` is the network's lower-case name (`x`,
/// `mastodon`, `bluesky`, `instagram`, `threads`, `telegram`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
pub struct Post {
    pub network: String,
    /// The post's own page.
    pub url: String,
    pub author: Author,
    /// Plain text, line breaks kept; links, mentions and hashtags as the post shows them.
    pub text: String,
    /// Where the text holds a link, mention or hashtag: UTF-16 offsets into `text`, in order,
    /// never overlapping. Absent when there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<Entity>,
    /// When the post was published, RFC 3339 with its time; `null` when the network's answer
    /// gives no time.
    pub published: Option<DateTime<Utc>>,
    /// Its photos and videos, in order, at most [`MEDIA_CAP`]. `[]` when it has none.
    #[serde(default)]
    pub media: Vec<Media>,
    /// The post it quotes, without that post's own `quoted`.
    #[serde(default)]
    #[schema(no_recursion)]
    pub quoted: Option<Box<Post>>,
    /// How many likes, replies and reposts it had when read (`read_at`).
    #[serde(default)]
    pub counts: Option<Counts>,
    /// Its language (BCP 47), when the network names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// The warning its author put over the text (Mastodon's content warning): show it first and
    /// the text only on a press.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_warning: Option<String>,
    /// The network marks its media sensitive: hide the media behind a press.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sensitive: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[schema(as = PostAuthor)]
pub struct Author {
    pub name: Option<String>,
    /// The account's handle without `@`: `jack` on X, `Gargron@mastodon.social` on Mastodon,
    /// `bsky.app` on Bluesky.
    pub handle: Option<String>,
    pub avatar: Option<String>,
    /// Whether the network shows the account as verified; `null` on a network without it.
    pub verified: Option<bool>,
    /// The account's page.
    pub url: Option<String>,
    /// Which mark a verified account carries, where the network has several: X's `blue`,
    /// `business` or `government`; Bluesky's `verifier` for a trusted verifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_type: Option<String>,
    /// The avatar's shape where the network varies it (X: `circle`, `square`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_shape: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[schema(as = PostEntityKind)]
#[serde(rename_all = "lowercase")]
pub enum EntityKind {
    Url,
    Mention,
    Hashtag,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[schema(as = PostEntity)]
pub struct Entity {
    pub kind: EntityKind,
    /// UTF-16 offset of its first character in `text`.
    pub start: u32,
    /// UTF-16 offset after its last character.
    pub end: u32,
    pub href: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[schema(as = PostMediaKind)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Photo,
    Video,
    Gif,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[schema(as = PostMedia)]
pub struct Media {
    pub kind: MediaKind,
    /// An image: the photo itself, or a video's or GIF's still (its `poster`).
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    /// A video's or GIF's still image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    /// The video itself, to play after a press: an MP4 (X: the best one of at most 720p), or an
    /// HLS playlist (Bluesky), as `video_type` says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_url: Option<String>,
    /// `video/mp4` or `application/x-mpegURL` (HLS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_type: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[schema(as = PostCounts)]
pub struct Counts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub likes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reposts: Option<u64>,
    /// When the counts were read: they refresh with the card.
    pub read_at: DateTime<Utc>,
}

impl Counts {
    /// Counts read now, or `None` when the network gave none.
    pub fn now(likes: Option<u64>, replies: Option<u64>, reposts: Option<u64>) -> Option<Self> {
        (likes.is_some() || replies.is_some() || reposts.is_some()).then(|| Self {
            likes,
            replies,
            reposts,
            read_at: Utc::now(),
        })
    }
}

/// A public `http(s)` link on a named host, at most [`URL_CAP`] bytes, as every image a card
/// names is (`model::private_web_link`).
fn public_link(s: &str) -> bool {
    s.len() <= URL_CAP
        && url::Url::parse(s).is_ok_and(|u| {
            matches!(u.scheme(), "https" | "http")
                && u.host_str().is_some()
                && u.username().is_empty()
                && u.password().is_none()
        })
        && !crate::model::private_web_link(s)
}
fn link(value: Option<String>) -> Option<String> {
    value.filter(|v| public_link(v))
}
fn capped(value: Option<String>, max: usize) -> Option<String> {
    value
        .map(|mut v| {
            crate::model::truncate(&mut v, max);
            v.trim().to_owned()
        })
        .filter(|v| !v.is_empty())
}
fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

impl Post {
    /// The post within its bounds: `None` when it names no network or no page of its own. Its
    /// text is cut at [`TEXT_CAP`] (with `…`, and the entities past the cut dropped), its media
    /// at [`MEDIA_CAP`], and every URL that is not a public web link is dropped. A quoted post
    /// keeps no `quoted` of its own and is cut at [`QUOTED_TEXT_CAP`].
    pub fn bounded(self) -> Option<Self> {
        self.within(TEXT_CAP, true)
    }
    fn within(mut self, text_cap: usize, top: bool) -> Option<Self> {
        let network = self.network.trim().to_ascii_lowercase();
        if network.is_empty()
            || network.len() > 32
            || !network
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || !public_link(&self.url)
        {
            return None;
        }
        self.network = network;
        let author = std::mem::take(&mut self.author);
        self.author = Author {
            name: capped(author.name, NAME_CAP),
            handle: capped(author.handle, NAME_CAP),
            avatar: link(author.avatar),
            verified: author.verified,
            url: link(author.url),
            verified_type: capped(author.verified_type, 32),
            avatar_shape: capped(author.avatar_shape, 32),
        };
        // A NUL (which PostgreSQL stores in no text) becomes U+FFFD, one UTF-16 unit as it was, so
        // the entities' offsets stay where they were.
        if self.text.contains('\0') {
            self.text = self.text.replace('\0', "\u{fffd}");
        }
        let cut = self.text.len() > text_cap;
        if cut {
            crate::model::truncate(&mut self.text, text_cap.saturating_sub('…'.len_utf8()));
            self.text = format!("{}…", self.text.trim_end());
        }
        let len = utf16_len(&self.text);
        let mut last = 0;
        self.entities.sort_by_key(|e| (e.start, e.end));
        self.entities.retain(|e| {
            let keep = e.start < e.end && e.start >= last && e.end <= len && public_link(&e.href);
            if keep {
                last = e.end;
            }
            keep
        });
        // An entity the cut ran through would link only part of what it names.
        if cut {
            self.entities.retain(|e| e.end < len);
        }
        self.entities.truncate(ENTITIES_CAP);
        self.media = std::mem::take(&mut self.media)
            .into_iter()
            .filter_map(Media::bounded)
            .take(MEDIA_CAP)
            .collect();
        self.quoted = self
            .quoted
            .take()
            .filter(|_| top)
            .and_then(|q| (*q).within(QUOTED_TEXT_CAP, false))
            .map(|mut q| {
                q.quoted = None;
                Box::new(q)
            });
        self.language = capped(self.language, 35)
            .filter(|l| l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && l != "und");
        self.content_warning = capped(self.content_warning, WARNING_CAP);
        Some(self)
    }
    /// Gives up one of the parts a document too large drops first: the quoted post's entities
    /// and alt texts, then the post's own, then the quoted post's media, the quoted post, and
    /// the post's media from the last. False when none is left.
    pub fn shed(&mut self) -> bool {
        if let Some(q) = self.quoted.as_mut() {
            if !q.entities.is_empty() {
                q.entities.clear();
                return true;
            }
        }
        if !self.entities.is_empty() {
            self.entities.clear();
            return true;
        }
        let alts = |media: &mut Vec<Media>| {
            let had = media.iter().any(|m| m.alt.is_some());
            media.iter_mut().for_each(|m| m.alt = None);
            had
        };
        if self.quoted.as_mut().is_some_and(|q| alts(&mut q.media)) || alts(&mut self.media) {
            return true;
        }
        if self
            .quoted
            .as_mut()
            .is_some_and(|q| q.media.pop().is_some())
        {
            return true;
        }
        self.quoted.take().is_some() || self.media.pop().is_some()
    }
    /// The image a card of this post shows as its `image` for older clients: its first photo or
    /// video still, none when its media is sensitive.
    pub fn first_image(&self) -> Option<String> {
        if self.sensitive {
            return None;
        }
        self.media.first().map(|m| m.url.clone())
    }
}

impl Media {
    fn bounded(mut self) -> Option<Self> {
        if !public_link(&self.url) {
            return None;
        }
        self.alt = capped(self.alt, ALT_CAP);
        self.poster = link(self.poster);
        self.video_url = link(self.video_url).filter(|v| v.starts_with("https://"));
        self.video_type = self.video_type.filter(|t| {
            self.video_url.is_some() && matches!(t.as_str(), "video/mp4" | "application/x-mpegURL")
        });
        self.width = self.width.filter(|w| (1..=100_000).contains(w));
        self.height = self.height.filter(|h| (1..=100_000).contains(h));
        Some(self)
    }
    /// A photo at `url`.
    pub fn photo(
        url: String,
        width: Option<u32>,
        height: Option<u32>,
        alt: Option<String>,
    ) -> Self {
        Self {
            kind: MediaKind::Photo,
            url,
            width,
            height,
            alt,
            poster: None,
            video_url: None,
            video_type: None,
        }
    }
    /// A video (or GIF) whose still is `poster`, playing `video` (an MP4 unless `video_type`
    /// says otherwise).
    pub fn video(
        kind: MediaKind,
        poster: String,
        video: Option<String>,
        video_type: &str,
        size: (Option<u32>, Option<u32>),
        alt: Option<String>,
    ) -> Self {
        Self {
            kind,
            url: poster.clone(),
            width: size.0,
            height: size.1,
            alt,
            poster: Some(poster),
            video_type: video.as_ref().map(|_| video_type.to_owned()),
            video_url: video,
        }
    }
}

/// A post's text built piece by piece, its links, mentions and hashtags recorded where they are
/// ([`Entity`], UTF-16 offsets) as they are added.
#[derive(Default)]
pub struct Text {
    text: String,
    at: u32,
    entities: Vec<Entity>,
}
impl Text {
    pub fn push(&mut self, s: &str) {
        self.text.push_str(s);
        self.at += utf16_len(s);
    }
    /// `shown`, linking to `href` when it is a web link (else plain text).
    pub fn link(&mut self, kind: EntityKind, shown: &str, href: &str) {
        let start = self.at;
        self.push(shown);
        if !shown.is_empty() && crate::sources::web_url(href).is_some() {
            self.entities.push(Entity {
                kind,
                start,
                end: self.at,
                href: href.to_owned(),
            });
        }
    }
    /// The text without the white space at its end, and its entities.
    pub fn finish(mut self) -> (String, Vec<Entity>) {
        let kept = self.text.trim_end().len();
        self.text.truncate(kept);
        let len = utf16_len(&self.text);
        self.entities.retain(|e| e.end <= len);
        (self.text, self.entities)
    }
}

/// The entities of `text` from spans given in UTF-8 byte offsets (Bluesky's facets): each span
/// that falls on character boundaries, as UTF-16 offsets.
pub fn from_bytes(
    text: &str,
    spans: impl IntoIterator<Item = (usize, usize, EntityKind, String)>,
) -> Vec<Entity> {
    let mut out: Vec<Entity> = spans
        .into_iter()
        .filter(|(start, end, _, _)| {
            start < end
                && *end <= text.len()
                && text.is_char_boundary(*start)
                && text.is_char_boundary(*end)
        })
        .map(|(start, end, kind, href)| Entity {
            kind,
            start: utf16_len(&text[..start]),
            end: utf16_len(&text[..end]),
            href,
        })
        .collect();
    out.sort_by_key(|e| (e.start, e.end));
    out
}

/// The entities of `text` for links found in order (`(shown, kind, href)`): each one at the
/// first place at or after the last one where `text` holds what it shows (Mastodon's links,
/// read from its HTML). Only the first [`TEXT_CAP`] bytes are searched, the most a stored post
/// keeps ([`Post::bounded`] drops the entities past its cut). A link whose text lies only past
/// them ends the search, as every later link lies past them too: no link is placed on earlier
/// text. Whether a link missing from the kept text lies past it is checked for at most
/// [`ENTITIES_CAP`] links; past that, the search ends. The UTF-16 offsets are counted on from the
/// last link, never from the start: the work stays linear in the text and the links.
pub fn find_in(
    text: &str,
    links: impl IntoIterator<Item = (String, EntityKind, String)>,
) -> Vec<Entity> {
    let mut kept = TEXT_CAP.min(text.len());
    while !text.is_char_boundary(kept) {
        kept -= 1;
    }
    let (all, text) = (text, &text[..kept]);
    // The byte where the search goes on, and the UTF-16 units before it.
    let (mut from, mut units) = (0, 0);
    let mut checked = 0;
    let mut out = vec![];
    for (shown, kind, href) in links {
        let shown = shown.trim();
        if shown.is_empty() {
            continue;
        }
        let Some(at) = text[from..].find(shown).map(|at| at + from) else {
            if kept < all.len() {
                checked += 1;
                if checked > ENTITIES_CAP || all[from..].contains(shown) {
                    break;
                }
            }
            continue;
        };
        let start = units + utf16_len(&text[from..at]);
        let end = start + utf16_len(shown);
        out.push(Entity {
            kind,
            start,
            end,
            href,
        });
        (from, units) = (at + shown.len(), end);
    }
    out
}

/// An RFC 3339 time.
pub fn time(value: &serde_json::Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link's offsets count UTF-16 units on from the last link (a character past the Basic
    /// Multilingual Plane is two), a link found only past the text a post keeps is none, and
    /// thousands of links after a long text take a fraction of a second of CPU time (searched
    /// and counted from the start each, they took minutes).
    #[test]
    fn links_are_found_in_order_within_the_kept_text() {
        let tag = |t: &str| {
            (
                t.to_owned(),
                EntityKind::Hashtag,
                format!("https://m.example/{t}"),
            )
        };
        let e = find_in("😀 #a é #b 😀 #a", [tag("#a"), tag("#b"), tag("#a")]);
        let at: Vec<_> = e.iter().map(|e| (e.start, e.end)).collect();
        assert_eq!(at, [(3, 5), (8, 10), (14, 16)]);
        let past = format!("{} #c", "x".repeat(TEXT_CAP));
        assert!(find_in(&past, [tag("#c")]).is_empty());
        // A link whose text lies only past the kept text ends the search: a later one is never
        // placed on earlier text that shows the same. One shown nowhere is skipped.
        let late = format!("#d {} #e #d", "x".repeat(TEXT_CAP));
        assert!(find_in(&late, [tag("#e"), tag("#d")]).is_empty());
        let e = find_in(&late, [tag("#none"), tag("#d")]);
        assert_eq!(e.iter().map(|e| e.start).collect::<Vec<_>>(), [0]);
        let long = format!("{}{}", "word ".repeat(50_000), "#t ".repeat(8_000));
        let started = crate::capability::thread_cpu_time();
        let e = find_in(&long, (0..8_000).map(|_| tag("#t")));
        let used = crate::capability::thread_cpu_time() - started;
        assert!(used < std::time::Duration::from_secs(5), "{used:?}");
        assert!(e.is_empty());
        let near = format!("{}{}", "word ".repeat(250), "#t ".repeat(8_000));
        let e = find_in(&near, (0..8_000).map(|_| tag("#t")));
        assert_eq!(e.len(), (TEXT_CAP - 1250) / 3);
        assert_eq!((e[1].start, e[1].end), (1253, 1255));
    }

    fn post(text: &str) -> Post {
        Post {
            network: "x".into(),
            url: "https://x.com/jack/status/20".into(),
            text: text.into(),
            ..Post::default()
        }
    }

    #[test]
    fn a_post_needs_a_network_and_a_public_page() {
        assert!(post("a").bounded().is_some());
        for (network, url) in [
            ("", "https://x.com/jack/status/20"),
            ("X Network", "https://x.com/jack/status/20"),
            ("x", "javascript:alert(1)"),
            ("x", "https://localhost/a"),
            ("x", "https://user@x.com/a"),
        ] {
            let mut p = post("a");
            p.network = network.into();
            p.url = url.into();
            assert!(p.bounded().is_none(), "{network} {url}");
        }
        let mut p = post("a");
        p.network = " Mastodon ".into();
        assert_eq!(p.bounded().unwrap().network, "mastodon");
    }

    #[test]
    fn text_entities_and_media_stay_within_bounds() {
        let mut p = post(&"é".repeat(TEXT_CAP));
        p.entities = vec![
            Entity {
                kind: EntityKind::Url,
                start: 0,
                end: 2,
                href: "https://e.example.com/".into(),
            },
            // Overlaps the one before.
            Entity {
                kind: EntityKind::Url,
                start: 1,
                end: 3,
                href: "https://e.example.com/".into(),
            },
            Entity {
                kind: EntityKind::Mention,
                start: 3,
                end: 4,
                href: "javascript:x".into(),
            },
            // Past the cut.
            Entity {
                kind: EntityKind::Hashtag,
                start: 740,
                end: 760,
                href: "https://e.example.com/t".into(),
            },
        ];
        p.media = (0..6)
            .map(|i| {
                Media::photo(
                    format!("https://pbs.example.com/{i}.jpg"),
                    Some(1),
                    None,
                    None,
                )
            })
            .chain([Media::photo(
                "http://127.0.0.1/x.jpg".into(),
                None,
                None,
                None,
            )])
            .collect();
        p.media.insert(
            0,
            Media::video(
                MediaKind::Video,
                "https://pbs.example.com/v.jpg".into(),
                Some("http://video.example.com/v.mp4".into()),
                "video/mp4",
                (Some(0), Some(720)),
                Some("a".repeat(900)),
            ),
        );
        let p = p.bounded().unwrap();
        assert!(p.text.len() <= TEXT_CAP && p.text.ends_with('…'));
        assert_eq!(p.entities.len(), 1);
        assert_eq!(p.media.len(), MEDIA_CAP);
        // Only an https video plays; a type without a video says nothing.
        assert_eq!(
            (&p.media[0].video_url, &p.media[0].video_type),
            (&None, &None)
        );
        assert_eq!((p.media[0].width, p.media[0].height), (None, Some(720)));
        assert_eq!(p.media[0].alt.as_ref().unwrap().len(), ALT_CAP);
    }

    /// A text that ends with `…` of its own (X's shortened `display_url`) keeps the link there;
    /// only a cut drops the entity it ran through. A NUL keeps the offsets after it.
    #[test]
    fn only_a_cut_drops_the_last_entity() {
        let link = |start, end| Entity {
            kind: EntityKind::Url,
            start,
            end,
            href: "https://example.com/a/b".into(),
        };
        let mut p = post("see example.com/a…");
        p.entities = vec![link(4, 18)];
        assert_eq!(p.bounded().unwrap().entities.len(), 1);
        // Cut to 1,497 bytes and `…`: 1,498 UTF-16 units; an entity ending at the `…` ran
        // through the cut.
        let mut p = post(&format!("{}x", "a".repeat(TEXT_CAP)));
        p.entities = vec![link(0, 1), link(1490, 1498)];
        let p = p.bounded().unwrap();
        assert_eq!(utf16_len(&p.text), 1498);
        assert_eq!(p.entities, vec![link(0, 1)]);
        let mut p = post("a\0 b");
        p.entities = vec![link(3, 4)];
        let p = p.bounded().unwrap();
        assert_eq!((p.text.as_str(), p.entities.len()), ("a\u{fffd} b", 1));
    }

    #[test]
    fn a_quoted_post_quotes_nothing_itself() {
        let mut inner = post("inner");
        inner.url = "https://x.com/b/status/2".into();
        let mut quoted = post(&"q".repeat(2000));
        quoted.quoted = Some(Box::new(inner));
        let mut p = post("outer");
        p.quoted = Some(Box::new(quoted));
        let p = p.bounded().unwrap();
        let q = p.quoted.unwrap();
        assert!(q.quoted.is_none());
        assert!(q.text.len() <= QUOTED_TEXT_CAP);
    }

    #[test]
    fn shedding_goes_from_the_least_to_the_most_shown() {
        let photo = |n: u8| {
            Media::photo(
                format!("https://p.example.com/{n}"),
                None,
                None,
                Some("alt".into()),
            )
        };
        let entity = || Entity {
            kind: EntityKind::Url,
            start: 0,
            end: 1,
            href: "https://e.example.com/".into(),
        };
        let mut quoted = post("q");
        quoted.entities = vec![entity()];
        quoted.media = vec![photo(1)];
        let mut p = post("p");
        p.entities = vec![entity()];
        p.media = vec![photo(2), photo(3)];
        p.quoted = Some(Box::new(quoted));
        let mut steps = 0;
        while p.shed() {
            steps += 1;
        }
        // Quoted entities, own entities, quoted alts, own alts, quoted photo, quoted, two photos.
        assert_eq!(steps, 8);
        assert!(p.media.is_empty() && p.quoted.is_none() && p.text == "p");
    }

    #[test]
    fn offsets_are_utf16() {
        let mut t = Text::default();
        t.push("😀 ");
        t.link(EntityKind::Mention, "@a", "https://x.com/a");
        t.push(" é ");
        t.link(EntityKind::Url, "x", "not a link");
        t.push("  \n");
        let (text, entities) = t.finish();
        assert_eq!(text, "😀 @a é x");
        assert_eq!((entities[0].start, entities[0].end), (3, 5));
        assert_eq!(entities.len(), 1);
        let text = "é #tag @b";
        let e = from_bytes(
            text,
            [
                (
                    3,
                    7,
                    EntityKind::Hashtag,
                    "https://bsky.app/hashtag/tag".into(),
                ),
                (1, 2, EntityKind::Url, "https://x".into()),
                (8, 99, EntityKind::Url, "https://x".into()),
            ],
        );
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].start, e[0].end), (2, 6));
        let e = find_in(
            "a @b c @b",
            [
                (
                    "@b".into(),
                    EntityKind::Mention,
                    "https://m.example.com/@b".into(),
                ),
                (
                    "@b".into(),
                    EntityKind::Mention,
                    "https://m.example.com/@b".into(),
                ),
                (
                    "nowhere".into(),
                    EntityKind::Url,
                    "https://m.example.com/".into(),
                ),
            ],
        );
        assert_eq!(e.iter().map(|e| e.start).collect::<Vec<_>>(), [2, 7]);
    }
}
