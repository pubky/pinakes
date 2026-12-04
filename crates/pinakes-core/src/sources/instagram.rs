//! Instagram posts, reels and profiles, from their pages' Open Graph tags when Instagram
//! writes them for a request without an account; its oEmbed endpoint needs an app token and is
//! not used. A profile answers the sign-in redirect: the plain card, marked `blocked`. A post or
//! reel page names the object (`Name on Instagram: "caption"`, its image, and its own address in
//! `og:url`) when the post is public; a page without them (a removed or private post) gives the
//! plain card, "Post on instagram.com". No key, no account. Every spelling (instagr.am, a
//! capitalised name, no trailing slash, `/{name}/p/{code}/`) is one resource at
//! `https://www.instagram.com/{name}/`, `/p/{code}/` or `/reel/{code}/`. A post's page also
//! carries the post's data for the page's own script (its `xig_polaris_media`): the author's
//! picture and the photos at their own size, which the card's `post` takes when it is there.
use super::{
    social::{self, Body, OpenGraph, Shape},
    Context, Example, Source,
};
use crate::model::ResourceMeta;
use crate::post::{Media, MediaKind};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use serde_json::Value;

pub struct Instagram;

const SITE: &str = "instagram.com";
/// First path segments that are Instagram's own pages, never a name.
const RESERVED: &[&str] = &[
    "about",
    "accounts",
    "api",
    "challenge",
    "developer",
    "direct",
    "emails",
    "explore",
    "legal",
    "login",
    "nametag",
    "oauth",
    "p",
    "press",
    "privacy",
    "reel",
    "reels",
    "s",
    "static",
    "stories",
    "tv",
];

/// A post code: letters, digits, `_` and `-`.
fn code(value: &str) -> bool {
    (6..=40).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
fn name(value: &str) -> bool {
    social::handle(value, 30) && !RESERVED.contains(&value.to_ascii_lowercase().as_str())
}

/// What an Instagram link names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Profile(String),
    Post(String),
    Reel(String),
}

impl Target {
    /// `https://www.instagram.com/{name}/`, `/p/{code}/`, `/reel/{code}/` (also `/tv/`), on
    /// instagram.com with or without `www.`, and instagr.am. A post or reel address may carry its
    /// author's name first (`/{name}/p/{code}/`, the form a post page gives itself in `og:url`):
    /// the code alone names the object.
    pub fn of_uri(uri: &str) -> Option<Self> {
        let url = super::kit::web_url(uri)?;
        if !matches!(
            url.host_str()?,
            "instagram.com" | "www.instagram.com" | "instagr.am" | "www.instagr.am"
        ) {
            return None;
        }
        let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
        match segments.as_slice() {
            ["p", post] if code(post) => Some(Self::Post((*post).to_owned())),
            ["reel" | "tv", post] if code(post) => Some(Self::Reel((*post).to_owned())),
            [user, "p", post] if name(user) && code(post) => Some(Self::Post((*post).to_owned())),
            [user, "reel", post] if name(user) && code(post) => {
                Some(Self::Reel((*post).to_owned()))
            }
            [user] if name(user) => Some(Self::Profile(user.to_ascii_lowercase())),
            _ => None,
        }
    }
    pub fn root(&self) -> String {
        match self {
            Self::Profile(name) => format!("https://www.instagram.com/{name}/"),
            Self::Post(code) => format!("https://www.instagram.com/p/{code}/"),
            Self::Reel(code) => format!("https://www.instagram.com/reel/{code}/"),
        }
    }
    /// The code of a post or reel (one code space: Instagram serves a reel under `/p/` too).
    fn code(&self) -> Option<&str> {
        match self {
            Self::Profile(_) => None,
            Self::Post(code) | Self::Reel(code) => Some(code),
        }
    }
    fn shape(&self) -> Shape {
        match self {
            Self::Profile(_) => Shape::Profile,
            Self::Post(_) => Shape::Post,
            Self::Reel(_) => Shape::Video,
        }
    }
}

/// What a post's or reel's page adds to its tags, from the data it carries for its own script
/// (the post's `xig_polaris_media`, in a `<script type="application/json">`): the author's picture
/// and name, and the photos at their own aspect. Empty when the page carries none of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageData {
    /// The author's picture (`profile_pic_url`).
    pub avatar: Option<String>,
    /// The author's name on Instagram (`username`).
    pub handle: Option<String>,
    /// The post's photos (a carousel's in order) or its video's still, each the uncropped image
    /// [`best_image`] picks.
    pub media: Vec<Media>,
}

/// The widest image a photo is named by: the largest uncropped one Instagram offers up to this
/// width (its feed's), so a client is not sent the original.
const IMAGE_WIDTH: u64 = 1080;
/// The largest side an original's or an image's size is believed at, as `Media::bounded` keeps.
const SIZE_CAP: u64 = 100_000;
/// How deep the page's data is searched for the post.
const DATA_DEPTH: usize = 64;

/// The data a post's page carries for the post with `code` (see [`PageData`]).
pub fn page_data(html: &scraper::Html, code: &str) -> PageData {
    let selector =
        scraper::Selector::parse(r#"script[type="application/json"]"#).expect("static selector");
    for script in html.select(&selector) {
        let text: String = script.text().collect();
        if !text.contains("xig_polaris_media") || !text.contains(code) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(item) = find_post(&value, code, 0) {
            return of_post(item);
        }
    }
    PageData::default()
}

/// The object of the post with `code` that names its images (`image_versions2`, or a carousel's
/// `carousel_media`). Other posts on the page (the author's recent ones) have other codes.
fn find_post<'a>(value: &'a Value, code: &str, depth: usize) -> Option<&'a Value> {
    if depth > DATA_DEPTH {
        return None;
    }
    match value {
        Value::Object(map) => {
            if map.get("code").and_then(Value::as_str) == Some(code)
                && (map.contains_key("image_versions2") || map.contains_key("carousel_media"))
            {
                return Some(value);
            }
            map.values().find_map(|v| find_post(v, code, depth + 1))
        }
        Value::Array(items) => items.iter().find_map(|v| find_post(v, code, depth + 1)),
        _ => None,
    }
}

fn of_post(post: &Value) -> PageData {
    let text = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let user = &post["user"];
    let media = match post["carousel_media"].as_array() {
        Some(items) if !items.is_empty() => items.iter().filter_map(one_media).collect(),
        _ => one_media(post).into_iter().collect(),
    };
    PageData {
        avatar: text(&user["profile_pic_url"])
            .or_else(|| text(&user["profile_image_uri"]))
            .filter(|u| u.starts_with("https://")),
        handle: text(&user["username"]).filter(|n| name(n)),
        media,
    }
}

/// One photo with its image's size, or one video's still (`media_type` 2) with the video's size
/// (`original_width`, `original_height`; its still may be smaller), at [`best_image`]'s pick.
fn one_media(item: &Value) -> Option<Media> {
    let positive = |v: &Value| v.as_u64().filter(|n| (1..=SIZE_CAP).contains(n));
    let original = positive(&item["original_width"]).zip(positive(&item["original_height"]));
    let video = item["media_type"].as_u64() == Some(2)
        || item
            .get("video_versions")
            .is_some_and(|v| v.as_array().is_some_and(|v| !v.is_empty()));
    let (url, image) = best_image(item["image_versions2"]["candidates"].as_array()?, original)?;
    let (width, height) = match (video, original) {
        (true, Some(original)) => original,
        _ => image,
    };
    let size = (u32::try_from(width).ok(), u32::try_from(height).ok());
    let alt = item["accessibility_caption"]
        .as_str()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_owned);
    Some(match video {
        true => Media::video(MediaKind::Video, url, None, "", size, alt),
        false => Media::photo(url, size.0, size.1, alt),
    })
}

/// The largest uncropped image of `candidates` at most [`IMAGE_WIDTH`] wide (else the narrowest
/// one above it), with its pixels: the candidate's own `width` and `height` when it names them,
/// else [`served_size`] from the original's (`original`). One of no known size is skipped.
fn best_image(candidates: &[Value], original: Option<(u64, u64)>) -> Option<(String, (u64, u64))> {
    let mut fits: Option<(String, (u64, u64))> = None;
    let mut above: Option<(String, (u64, u64))> = None;
    for candidate in candidates {
        let Some(url) = candidate["url"]
            .as_str()
            .filter(|u| u.starts_with("https://"))
        else {
            continue;
        };
        let transform = transform(url);
        if transform.split('_').any(cropped) {
            continue;
        }
        let named = candidate["width"]
            .as_u64()
            .filter(|w| (1..=SIZE_CAP).contains(w))
            .zip(
                candidate["height"]
                    .as_u64()
                    .filter(|h| (1..=SIZE_CAP).contains(h)),
            );
        let Some(size) = named.or_else(|| served_size(&transform, original?)) else {
            continue;
        };
        let narrow = size.0 <= IMAGE_WIDTH;
        let slot = if narrow { &mut fits } else { &mut above };
        let better = slot.as_ref().is_none_or(|(_, held)| {
            if narrow {
                size.0 > held.0
            } else {
                size.0 < held.0
            }
        });
        if better {
            *slot = Some((url.to_owned(), size));
        }
    }
    fits.or(above)
}

/// The `stp` parameter of an image's address on Instagram's CDN: how it was made from the
/// original (`dst-jpg_e35_p1080x1080_tt6`); empty for none.
fn transform(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "stp")
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default()
}

/// The size of the image Instagram's CDN serves for a photo whose original is `(w, h)` under
/// `transform`, as the sizes it names in other answers show (the Threads pages' candidates in the
/// test fixtures carry their `width` and `height`): no size is the original; `p{n}x{n}` on a
/// portrait or square original makes its width n; an uncropped `s{w}x{h}` on a square or
/// landscape one fits it in that box; never larger than the original, sides rounded half up.
/// None for a crop and for a size seen on no such original. A video's still may be smaller than
/// this says (its original is the video's): it only orders a video's stills.
fn served_size(transform: &str, (w, h): (u64, u64)) -> Option<(u64, u64)> {
    let tokens: Vec<&str> = transform.split('_').collect();
    // A crop, or a size this does not read (past the cap), is no known size.
    let size_like = |t: &str| {
        t.strip_prefix(['p', 's'])
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    if tokens
        .iter()
        .any(|t| cropped(t) || (size_like(t) && sized(t, 'p').or_else(|| sized(t, 's')).is_none()))
    {
        return None;
    }
    let sizes: Vec<((u64, u64), char)> = tokens
        .iter()
        .filter_map(|t| {
            sized(t, 'p')
                .map(|b| (b, 'p'))
                .or_else(|| sized(t, 's').map(|b| (b, 's')))
        })
        .collect();
    let round = |n: u64, d: u64| ((n * 2 + d) / (d * 2)).max(1);
    match sizes.as_slice() {
        [] => Some((w, h)),
        [((bw, _), 'p')] if w <= h => Some(if w <= *bw {
            (w, h)
        } else {
            (*bw, round(h * bw, w))
        }),
        [((bw, bh), 's')] if w >= h => Some(if w <= *bw && h <= *bh {
            (w, h)
        } else if w * bh >= h * bw {
            (*bw, round(h * bw, w))
        } else {
            (round(w * bh, h), *bh)
        }),
        _ => None,
    }
}

/// A crop in an `stp` transform: `c` and four numbers (`c0.288.2368.2368a`).
fn cropped(token: &str) -> bool {
    token
        .strip_prefix('c')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()) && rest.contains('.'))
}

/// A size in an `stp` transform with its letter: `p1080x1080`, `s640x640`.
fn sized(token: &str, letter: char) -> Option<(u64, u64)> {
    let (w, h) = token.strip_prefix(letter)?.split_once('x')?;
    let parse = |n: &str| n.parse::<u64>().ok().filter(|n| (1..=SIZE_CAP).contains(n));
    Some((parse(w)?, parse(h)?))
}

/// The card of a profile from its page's tags (`Name (@name) • Instagram photos and videos`,
/// a description of counts and bio), when Instagram wrote them; else the plain card.
pub fn profile_card(doc: ResourceMeta, name: &str, tags: &OpenGraph) -> ResourceMeta {
    let mut doc = Shape::Profile.card(doc, SITE);
    let (display, titled) = tags
        .title
        .as_deref()
        .map(social::name_and_handle)
        .unwrap_or_default();
    if titled.is_some_and(|t| t.eq_ignore_ascii_case(name)) {
        doc.name = display.or(doc.name);
        doc.description = tags.description.as_deref().and_then(|d| {
            let bio = d
                .split(" - ")
                .nth(1)
                .unwrap_or(d)
                .split(" • ")
                .skip_while(|part| {
                    part.ends_with(" Followers")
                        || part.ends_with(" Following")
                        || part.ends_with(" Posts")
                })
                .collect::<Vec<_>>()
                .join(" • ");
            let bio = bio.trim();
            (!bio.is_empty()).then(|| social::excerpt(bio, 200))
        });
        doc.image = tags.image.clone();
    }
    social::fact(&mut doc, "handle", Some(name.to_owned()));
    doc
}

/// A post page's title as its author and caption: `{author} on Instagram: "{caption}"`, the
/// caption without the one pair of quotes Instagram wraps it in (its own quotes stay). A title
/// in another form is all caption.
fn title_parts(title: &str) -> (Option<&str>, &str) {
    match title.split_once(" on Instagram: ") {
        Some((by, caption)) => {
            let caption = caption.trim();
            let caption = caption.strip_prefix('"').unwrap_or(caption);
            (
                Some(by.trim()),
                caption.strip_suffix('"').unwrap_or(caption),
            )
        }
        None => (None, title),
    }
}

/// The card of a post or reel from its page's tags, when Instagram wrote them on the object's own
/// page: a title naming the author (`Name on Instagram: "caption"`), and the address the page gives
/// itself (`og:url`, else the one the fetch ended at) with the link's code. Else the plain card,
/// marked `shape_only`: a removed post and a refused one answer the same tagless page, so a card
/// read before stays until a confirming read. The page's data (`page`) gives the `post` its
/// author's picture and its photos at their own size; without it the post has the page's image.
pub fn post_card(
    doc: ResourceMeta,
    target: &Target,
    tags: &OpenGraph,
    page: &PageData,
    ended_at: &url::Url,
) -> ResourceMeta {
    let mut doc = target.shape().card(doc, SITE);
    let own =
        Target::of_uri(tags.address(ended_at)).is_some_and(|page| page.code() == target.code());
    let title = tags
        .title
        .as_deref()
        .filter(|t| !t.eq_ignore_ascii_case("instagram"));
    let (true, Some(title)) = (own, title) else {
        return social::shape_only(doc);
    };
    let (by, caption) = title_parts(title);
    social::post_text(&mut doc, caption, by);
    if doc.description.is_none() {
        doc.description = tags
            .description
            .as_deref()
            .map(|d| social::excerpt_lines(d, 200));
    }
    doc.image = tags.image.clone();
    social::fact(&mut doc, "author_name", by.map(str::to_owned));
    // The account the page's own address names (`/{name}/p/{code}/`), when it names one.
    let handle = url::Url::parse(tags.address(ended_at))
        .ok()
        .and_then(|u| {
            let segments: Vec<String> = u.path_segments()?.map(str::to_owned).collect();
            matches!(
                segments.get(1).map(String::as_str),
                Some("p" | "reel" | "tv")
            )
            .then(|| segments.first().cloned())
            .flatten()
        })
        .filter(|n| name(n))
        .or_else(|| page.handle.clone());
    let mut post = social::page_post(
        "instagram",
        &target.root(),
        crate::post::Author {
            name: by.map(str::to_owned).or_else(|| handle.clone()),
            url: handle
                .as_ref()
                .map(|h| format!("https://www.instagram.com/{h}/")),
            handle,
            ..Default::default()
        },
        caption,
        tags.image.clone(),
        matches!(target, Target::Reel(_)),
    );
    post.author.avatar = page.avatar.clone();
    if !page.media.is_empty() {
        post.media = page.media.clone();
        // A reel is a video, whatever the page's data calls its one image.
        if let (Target::Reel(_), [one]) = (target, post.media.as_mut_slice()) {
            if one.kind == MediaKind::Photo {
                *one = Media::video(
                    MediaKind::Video,
                    one.url.clone(),
                    None,
                    "",
                    (one.width, one.height),
                    one.alt.take(),
                );
            }
        }
    }
    doc.post = Some(post);
    doc
}

#[async_trait]
impl Source for Instagram {
    fn name(&self) -> &'static str {
        "instagram"
    }
    fn site(&self, _uri: &str) -> Option<&'static str> {
        Some("Instagram")
    }
    fn e2e(&self) -> Option<super::E2e> {
        use super::{E2e, E2eAnswer, E2eSample};
        Some(E2e {
            // A post page and a reel page that carry no tags of the object: the plain cards.
            samples: &[
                E2eSample {
                    kind: "instagram",
                    uri: "https://www.instagram.com/p/C2vXx0yPvYq/",
                    card_type: "SocialMediaPosting",
                    group_with: None,
                },
                E2eSample {
                    kind: "instagram_reel",
                    uri: "https://www.instagram.com/reel/AAAAAAAAAAA/",
                    card_type: "VideoObject",
                    group_with: None,
                },
            ],
            answers: &[
                E2eAnswer {
                    host: "www.instagram.com",
                    path: "/p/C2vXx0yPvYq/",
                    query: &[],
                    header: None,
                    content_type: "text/html",
                    file: "post-C2vXx0yPvYq.html.gz",
                },
                E2eAnswer {
                    host: "www.instagram.com",
                    path: "/reel/AAAAAAAAAAA/",
                    query: &[],
                    header: None,
                    content_type: "text/html",
                    file: "reel-missing.html.gz",
                },
            ],
        })
    }
    fn reads(&self, uri: &str) -> bool {
        Target::of_uri(uri).is_some()
    }
    fn alias_root(&self, uri: &str) -> Option<String> {
        let root = Target::of_uri(uri)?.root();
        let (_, normalized, _) = crate::model::identity(uri).ok()?;
        (root != normalized).then_some(root)
    }
    fn facts(&self) -> &'static [&'static str] {
        &["author_name", "handle", "blocked"]
    }
    /// A post's card and a reel's (both quote the author's caption), and a profile's (its bio is
    /// its author's own text).
    fn social(&self, doc: &ResourceMeta) -> bool {
        matches!(
            doc.type_name.as_str(),
            "SocialMediaPosting" | "VideoObject" | "Person"
        )
    }
    /// A day: Instagram refuses a whole address that asks often, and a post's caption rarely
    /// changes. A removed post is still found at its next read.
    fn social_refresh_secs(&self) -> u64 {
        86400
    }
    fn examples(&self) -> &'static [Example] {
        &[
            Example {
                uri: "https://www.instagram.com/p/C2vXx0yPvYq/",
                card_type: "SocialMediaPosting",
            },
            Example {
                uri: "https://www.instagram.com/instagram/",
                card_type: "Person",
            },
        ]
    }
    async fn resolve(&self, cx: &Context<'_>, uri: &str) -> Result<ResourceMeta> {
        let target = Target::of_uri(uri).context("not an Instagram link")?;
        let doc = cx.card(uri, self);
        let mut doc = match social::page_body(cx, &target.root(), &[]).await? {
            Body::Read { body, url } => {
                let code = target.code().map(str::to_owned);
                let (tags, page) = crate::resolver::html::blocking(move || -> Result<_> {
                    let html = crate::resolver::html::document(&body)?;
                    let page = code
                        .as_deref()
                        .map(|code| page_data(&html, code))
                        .unwrap_or_default();
                    Ok((social::open_graph_of(&html), page))
                })
                .await??;
                match &target {
                    Target::Profile(name) => profile_card(doc, name, &tags),
                    _ => post_card(doc, &target, &tags, &page, &url),
                }
            }
            Body::Missing => cx.missing(uri, self),
            Body::Blocked => social::blocked(doc, target.shape(), SITE),
        };
        doc.source_root = Some(target.root());
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A title's caption loses only the one pair of quotes Instagram wraps it in: a caption that
    /// starts or ends with a quotation keeps its own quote marks.
    #[test]
    fn a_caption_keeps_its_own_quotes() {
        for (title, by, caption) in [
            (
                "Steve on Instagram: \"\"Stay hungry\" – Jobs\"",
                Some("Steve"),
                "\"Stay hungry\" – Jobs",
            ),
            (
                "Ann on Instagram: \"She said \"hi\"\"",
                Some("Ann"),
                "She said \"hi\"",
            ),
            (
                "Bo on Instagram: \"plain caption\"",
                Some("Bo"),
                "plain caption",
            ),
            ("Motorsport on Instagram: \"\"", Some("Motorsport"), ""),
            ("Instagram photo", None, "Instagram photo"),
        ] {
            assert_eq!(title_parts(title), (by, caption), "{title}");
        }
    }

    #[test]
    fn addresses() {
        for (uri, target) in [
            (
                "https://www.instagram.com/Instagram",
                Target::Profile("instagram".into()),
            ),
            (
                "https://instagram.com/p/C2vXx0yPvYq/?igsh=x",
                Target::Post("C2vXx0yPvYq".into()),
            ),
            (
                "https://www.instagram.com/reel/C2vXx0yPvYq/",
                Target::Reel("C2vXx0yPvYq".into()),
            ),
            (
                "https://instagr.am/tv/C2vXx0yPvYq",
                Target::Reel("C2vXx0yPvYq".into()),
            ),
            (
                "https://www.instagram.com/motorsportcom/p/Df_H64Tul-0/",
                Target::Post("Df_H64Tul-0".into()),
            ),
            (
                "https://www.instagram.com/motorsportcom/reel/Df_H64Tul-0/",
                Target::Reel("Df_H64Tul-0".into()),
            ),
        ] {
            assert_eq!(Target::of_uri(uri), Some(target), "{uri}");
        }
        for uri in [
            "https://www.instagram.com/accounts/login/",
            "https://www.instagram.com/explore/tags/x/",
            "https://www.instagram.com/instagram/reels/",
            "https://www.instagram.com/p/x/",
            "https://www.instagram.com/stories/instagram/1/",
            "https://www.instagram.com/p/p/Df_H64Tul-0/",
            "https://www.instagram.com/motorsportcom/tv/Df_H64Tul-0/",
            "https://example.com/p/C2vXx0yPvYq/",
        ] {
            assert_eq!(Target::of_uri(uri), None, "{uri}");
        }
        assert_eq!(
            Instagram
                .alias_root("https://www.instagram.com/Instagram")
                .as_deref(),
            Some("https://www.instagram.com/instagram/")
        );
        assert_eq!(
            Instagram.alias_root("https://www.instagram.com/p/C2vXx0yPvYq/"),
            None
        );
        assert_eq!(
            Instagram
                .alias_root("https://www.instagram.com/motorsportcom/p/Df_H64Tul-0/")
                .as_deref(),
            Some("https://www.instagram.com/p/Df_H64Tul-0/")
        );
    }

    /// Instagram's sign-in page is no profile's name.
    #[test]
    fn the_sign_in_page_is_no_profile() {
        for uri in [
            "https://www.instagram.com/login",
            "https://instagram.com/Login/",
        ] {
            assert_eq!(Target::of_uri(uri), None, "{uri}");
            assert!(!Instagram.reads(uri), "{uri}");
        }
    }

    /// Instagram has no status of its own for a refusal: a 999 is a server error as any status
    /// above 500 is, a retry and not the blocked card.
    #[tokio::test(start_paused = true)]
    async fn a_999_is_a_server_error() {
        let profile = "https://www.instagram.com/instagram/";
        let (egress, _) = crate::sources::fixture::egress(vec![(
            profile,
            999,
            "text/html",
            b"<html></html>".to_vec(),
        )]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let error = Instagram.resolve(&cx, profile).await.unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::resolver::RetryLater>()
                .map(|retry| retry.class),
            Some("upstream")
        );
    }

    fn recorded_tags(file: &str) -> OpenGraph {
        let body = crate::sources::fixture::read("instagram", file);
        social::open_graph(&String::from_utf8_lossy(&body)).unwrap()
    }
    fn recorded_page(file: &str, code: &str) -> PageData {
        let body = crate::sources::fixture::read("instagram", file);
        let html = crate::resolver::html::document(&String::from_utf8_lossy(&body)).unwrap();
        page_data(&html, code)
    }

    /// A public post's page, as Instagram answers this host's request, names the post: the
    /// caption, its author and its image, and its own address with the code.
    #[test]
    fn a_public_post_page_names_the_post() {
        let target = Target::Post("Df_H64Tul-0".into());
        let tags = recorded_tags("post-Df_H64Tul-0.html.gz");
        let page = recorded_page("post-Df_H64Tul-0.html.gz", "Df_H64Tul-0");
        let ended_at = url::Url::parse(&target.root()).unwrap();
        let base = ResourceMeta::new(&target.root(), "instagram", 3600);
        let doc = post_card(base, &target, &tags, &page, &ended_at);
        crate::sources::kit::checked_doc(&Instagram, &doc);
        assert!(!doc.shape_only);
        assert_eq!(doc.type_name, "SocialMediaPosting");
        let name = doc.name.as_deref().unwrap();
        assert!(
            name.starts_with("MAX VERSTAPPEN GAVE GEORGE RUSSELL THE FINGER!"),
            "{name}"
        );
        assert!(doc
            .description
            .as_deref()
            .unwrap()
            .starts_with("MAX VERSTAPPEN"));
        assert_eq!(doc.attributes["author_name"], "Motorsport");
        assert!(doc
            .image
            .as_deref()
            .unwrap()
            .starts_with("https://scontent-hel3-1.cdninstagram.com/"));
        assert!(Instagram.social(&doc));
        // A post without a caption is named by its author, and its page's description keeps
        // its line breaks.
        let uncaptioned = OpenGraph {
            title: Some("Motorsport on Instagram: \"\"".into()),
            description: Some("12 likes  -  motorsport\n\n\non May 1".into()),
            ..recorded_tags("post-Df_H64Tul-0.html.gz")
        };
        let doc = post_card(
            ResourceMeta::new(&target.root(), "instagram", 3600),
            &target,
            &uncaptioned,
            &page,
            &ended_at,
        );
        assert_eq!(doc.name.as_deref(), Some("Post by Motorsport"));
        assert_eq!(
            doc.description.as_deref(),
            Some("12 likes - motorsport\n\non May 1")
        );
        // The same page read for a reel link of that code is the reel's own page too.
        let reel = Target::Reel("Df_H64Tul-0".into());
        let doc = post_card(
            ResourceMeta::new(&reel.root(), "instagram", 3600),
            &reel,
            &tags,
            &page,
            &ended_at,
        );
        crate::sources::kit::checked_doc(&Instagram, &doc);
        assert_eq!(doc.type_name, "VideoObject");
        assert_eq!(doc.attributes["author_name"], "Motorsport");
        let post = doc.post.unwrap();
        assert_eq!(post.network, "instagram");
        assert_eq!(post.url, "https://www.instagram.com/reel/Df_H64Tul-0/");
        assert_eq!(post.author.handle.as_deref(), Some("motorsportcom"));
        assert_eq!(post.author.name.as_deref(), Some("Motorsport"));
        // A reel's image is its video's still, at its size; the page names no video to play.
        assert_eq!(post.media[0].kind, crate::post::MediaKind::Video);
        assert_eq!(post.media[0].video_url, None);
        assert_eq!(
            (post.media[0].width, post.media[0].height),
            (Some(1080), Some(1343))
        );
        assert_eq!(post.media[0].poster.as_ref(), Some(&post.media[0].url));
    }

    /// A public post's page carries the post's data for its own script: the card's `post` takes
    /// the author's picture and the photo at its own aspect (the 2368x2944 original at 1080 wide,
    /// not the square thumbnail of `og:image`), with its description. The card's `image` stays
    /// the page's image.
    #[test]
    fn a_post_page_gives_the_avatar_and_the_photo_at_its_size() {
        let target = Target::Post("Df_H64Tul-0".into());
        let page = recorded_page("post-Df_H64Tul-0.html.gz", "Df_H64Tul-0");
        assert_eq!(page.handle.as_deref(), Some("motorsportcom"));
        let doc = post_card(
            ResourceMeta::new(&target.root(), "instagram", 3600),
            &target,
            &recorded_tags("post-Df_H64Tul-0.html.gz"),
            &page,
            &url::Url::parse(&target.root()).unwrap(),
        );
        assert!(doc.image.as_deref().unwrap().contains("s640x640"));
        let post = doc.post.unwrap().bounded().unwrap();
        let avatar = post.author.avatar.as_deref().unwrap();
        assert!(
            avatar
                .starts_with("https://scontent-hel3-1.cdninstagram.com/v/t51.82787-19/683587739_"),
            "{avatar}"
        );
        assert_eq!(post.media.len(), 1);
        let photo = &post.media[0];
        assert_eq!(photo.kind, MediaKind::Photo);
        assert!(
            photo.url.contains("stp=dst-jpg_e35_p1080x1080_tt6"),
            "{}",
            photo.url
        );
        assert_eq!((photo.width, photo.height), (Some(1080), Some(1343)));
        assert_eq!(
            photo.alt.as_deref(),
            Some("Max Verstappen giving George Russell the middle finger during FP3")
        );
        // Without the page's data the photo is the page's image, of no known size, and there is
        // no picture.
        let doc = post_card(
            ResourceMeta::new(&target.root(), "instagram", 3600),
            &target,
            &recorded_tags("post-Df_H64Tul-0.html.gz"),
            &PageData::default(),
            &url::Url::parse(&target.root()).unwrap(),
        );
        let post = doc.post.unwrap();
        assert_eq!(post.author.avatar, None);
        assert_eq!(post.media[0].url, doc.image.unwrap());
        assert_eq!((post.media[0].width, post.media[0].height), (None, None));
        // Another post on the page (the author's recent ones) is not this one's data, and a page
        // without the data gives none.
        assert_eq!(
            recorded_page("post-Df_H64Tul-0.html.gz", "Df7nsQbyvyF"),
            PageData::default()
        );
        assert_eq!(
            recorded_page("post-C2vXx0yPvYq.html.gz", "C2vXx0yPvYq"),
            PageData::default()
        );
    }

    fn candidate(stp: &str) -> Value {
        serde_json::json!({"url": format!("https://scontent.cdninstagram.com/v/a.jpg?stp={stp}&oh=1")})
    }

    /// The image a photo is named by: the largest uncropped one up to 1080 wide with its pixels,
    /// from the candidate's own size or from the original's and its `stp` size.
    #[test]
    fn the_largest_uncropped_image_up_to_1080_wide() {
        let portrait = [
            candidate("dst-jpg_e35_tt6"),
            candidate("dst-jpg_e35_p1080x1080_tt6"),
            candidate("dst-jpg_e35_p640x640_sh2.08_tt6"),
            candidate("c0.288.2368.2368a_dst-jpg_e35_s1080x1080_tt6"),
        ];
        let size = |c: &[Value], original| best_image(c, original).map(|(_, size)| size);
        assert_eq!(size(&portrait, Some((2368, 2944))), Some((1080, 1343)));
        // A landscape or square original is sized by its box (`s`); a portrait size (`p`) is
        // seen on none, so it is not guessed.
        let landscape = [
            candidate("dst-jpg_e35_tt6"),
            candidate("dst-jpg_e35_p1080x1080_tt6"),
            candidate("dst-jpg_e35_s1080x1080_sh2.08_tt6"),
            candidate("dst-jpg_e35_s640x640_sh2.08_tt6"),
        ];
        let (url, got) = best_image(&landscape, Some((3000, 2000))).unwrap();
        assert!(url.contains("s1080x1080"), "{url}");
        assert_eq!(got, (1080, 720));
        assert_eq!(size(&landscape, Some((2160, 2160))), Some((1080, 1080)));
        // An original narrower than every size is itself the largest that fits (the first of
        // equal ones).
        let (url, got) = best_image(&portrait, Some((800, 1000))).unwrap();
        assert!(url.contains("stp=dst-jpg_e35_tt6"), "{url}");
        assert_eq!(got, (800, 1000));
        // Only the original, wider than 1080: it, at its size.
        assert_eq!(size(&portrait[..1], Some((2368, 2944))), Some((2368, 2944)));
        // Without the original's size only a candidate naming its own size counts.
        assert_eq!(size(&portrait, None), None);
        let named = [
            serde_json::json!({"url": "https://scontent.cdninstagram.com/a.jpg", "width": 1440, "height": 1800}),
            serde_json::json!({"url": "https://scontent.cdninstagram.com/b.jpg", "width": 1080, "height": 1350}),
            serde_json::json!({"url": "https://scontent.cdninstagram.com/c.jpg", "width": 640, "height": 800}),
        ];
        let (url, got) = best_image(&named, None).unwrap();
        assert_eq!(
            (url.as_str(), got),
            ("https://scontent.cdninstagram.com/b.jpg", (1080, 1350))
        );
        // Crops, a box size (`s`) on a portrait, a size past the cap and non-https links are
        // skipped.
        let skipped = [
            candidate("c0.288.2368.2368a_dst-jpg_e35_s640x640_tt6"),
            candidate("dst-jpg_e35_s640x640_tt6"),
            candidate("dst-jpg_e35_p1080x99999999999_tt6"),
            serde_json::json!({"url": "http://scontent.cdninstagram.com/a.jpg?stp=dst-jpg_e35_tt6"}),
        ];
        assert_eq!(size(&skipped, Some((2368, 2944))), None);
    }

    /// The sizes worked out from an original's size and an `stp` transform are the ones
    /// Instagram's CDN names: every uncropped photo candidate in the recorded Threads pages
    /// (same CDN, same transforms, each with its `width` and `height`) of a size
    /// [`served_size`] knows.
    #[test]
    fn served_sizes_match_the_sizes_the_cdn_names() {
        fn photos<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
            match v {
                Value::Object(map) => {
                    if map.contains_key("image_versions2") && map.contains_key("original_width") {
                        out.push(v);
                    }
                    map.values().for_each(|v| photos(v, out));
                }
                Value::Array(items) => items.iter().for_each(|v| photos(v, out)),
                _ => {}
            }
        }
        let (mut rules, mut shapes) = (
            std::collections::BTreeMap::<&str, usize>::new(),
            std::collections::BTreeSet::new(),
        );
        for file in ["post-Der1HO7miy_.html.gz", "profile-threads.html.gz"] {
            let body = crate::sources::fixture::read("threads", file);
            let html = crate::resolver::html::document(&String::from_utf8_lossy(&body)).unwrap();
            let selector = scraper::Selector::parse(r#"script[type="application/json"]"#).unwrap();
            for script in html.select(&selector) {
                let Ok(value) = serde_json::from_str::<Value>(&script.text().collect::<String>())
                else {
                    continue;
                };
                let mut items = Vec::new();
                photos(&value, &mut items);
                for item in items.into_iter().filter(|i| i["media_type"] == 1) {
                    let original = (
                        item["original_width"].as_u64().unwrap(),
                        item["original_height"].as_u64().unwrap(),
                    );
                    let Some(candidates) = item["image_versions2"]["candidates"].as_array() else {
                        continue;
                    };
                    for c in candidates {
                        let url = c["url"].as_str().unwrap();
                        let named = (c["width"].as_u64().unwrap(), c["height"].as_u64().unwrap());
                        let stp = transform(url);
                        if stp.split('_').any(cropped) {
                            continue;
                        }
                        // Every uncropped photo of these pages is of a size this knows.
                        let size = served_size(&stp, original);
                        assert_eq!(size, Some(named), "{file} {original:?} {stp}");
                        let rule = ['p', 's']
                            .into_iter()
                            .find(|l| stp.split('_').any(|t| sized(t, *l).is_some()))
                            .map_or("none", |l| if l == 'p' { "p" } else { "s" });
                        *rules.entry(rule).or_default() += 1;
                        shapes.insert(original.0.cmp(&original.1));
                    }
                }
            }
        }
        // Each rule (`p`, `s`, no size) on several candidates, over portrait, square and
        // landscape originals.
        assert_eq!(rules.len(), 3, "{rules:?}");
        assert!(rules.values().all(|n| *n >= 5), "{rules:?}");
        assert_eq!(shapes.len(), 3, "{shapes:?}");
    }

    /// A carousel's items, in order, each at its own size; a video's still is a video with the
    /// video's size.
    #[test]
    fn a_carousel_and_a_video() {
        let item = |media_type: u64, w: u64, h: u64| {
            serde_json::json!({"media_type": media_type, "original_width": w, "original_height": h,
                "image_versions2": {"candidates": [candidate("dst-jpg_e35_p1080x1080_tt6"),
                    candidate("dst-jpg_e35_s1080x1080_tt6")]}})
        };
        let post = serde_json::json!({"data": {"xig_polaris_media": {"code": "Df_H64Tul-0",
            "carousel_media": [item(1, 1080, 1080), item(2, 1080, 1920), item(1, 1440, 1080)],
            "user": {"username": "someone", "profile_pic_url": "http://x.example/a.jpg"}}}});
        let page = of_post(find_post(&post, "Df_H64Tul-0", 0).unwrap());
        // A picture that is not an https link is none.
        assert_eq!(page.avatar, None);
        assert_eq!(page.handle.as_deref(), Some("someone"));
        let got: Vec<_> = page
            .media
            .iter()
            .map(|m| (m.kind, m.width, m.height, m.poster.is_some()))
            .collect();
        assert_eq!(
            got,
            [
                (MediaKind::Photo, Some(1080), Some(1080), false),
                (MediaKind::Video, Some(1080), Some(1920), true),
                (MediaKind::Photo, Some(1080), Some(810), false),
            ]
        );
        // A page whose script holds the post's data reads it whatever wraps it, and a second
        // post with its own images in the same script is that post's data, not this one's.
        let other = serde_json::json!({"code": "Df7nsQbyvyF", "media_type": 1,
            "original_width": 2160, "original_height": 2700,
            "image_versions2": {"candidates": [candidate("dst-jpg_e35_p640x640_tt6")]},
            "user": {"username": "other", "profile_pic_url": "https://scontent.cdninstagram.com/b.jpg"}});
        let both = serde_json::json!([other, post]);
        let html = crate::resolver::html::document(&format!(
            r#"<html><head><script type="application/json" data-sjs>{both}</script></head></html>"#
        ))
        .unwrap();
        assert_eq!(page_data(&html, "Df_H64Tul-0"), page);
        let theirs = page_data(&html, "Df7nsQbyvyF");
        assert_eq!(theirs.handle.as_deref(), Some("other"));
        assert_eq!(theirs.media.len(), 1);
        assert_eq!(
            (theirs.media[0].width, theirs.media[0].height),
            (Some(640), Some(800))
        );
        assert_eq!(page_data(&html, "AAAAAAAAAAA"), PageData::default());
    }

    /// A page without the post's tags (a removed or private post answers so, as does a reel that
    /// does not exist) and a page that names another post give the plain card, marked
    /// `shape_only`, so a card read before is not replaced by one read.
    #[test]
    fn a_page_without_the_posts_tags_is_the_plain_card() {
        let target = Target::Post("C2vXx0yPvYq".into());
        let ended_at = url::Url::parse(&target.root()).unwrap();
        let base = ResourceMeta::new(&target.root(), "instagram", 3600);
        for file in ["post-C2vXx0yPvYq.html.gz", "reel-missing.html.gz"] {
            let doc = post_card(
                base.clone(),
                &target,
                &recorded_tags(file),
                &recorded_page(file, "C2vXx0yPvYq"),
                &ended_at,
            );
            assert!(doc.shape_only, "{file}");
            assert_eq!(doc.name.as_deref(), Some("Post on instagram.com"), "{file}");
            assert_eq!((&doc.description, &doc.image), (&None, &None), "{file}");
        }
        // Another post's page (its og:url names another code): not this post's card.
        let other = recorded_tags("post-Df_H64Tul-0.html.gz");
        let other_page = recorded_page("post-Df_H64Tul-0.html.gz", "C2vXx0yPvYq");
        let doc = post_card(base.clone(), &target, &other, &other_page, &ended_at);
        assert!(doc.shape_only);
        assert_eq!(doc.name.as_deref(), Some("Post on instagram.com"));
        assert_eq!(doc.image, None);
        // Without og:url, the address the fetch ended at decides: the sign-in page is no post's.
        let no_url = OpenGraph {
            url: None,
            ..recorded_tags("post-Df_H64Tul-0.html.gz")
        };
        let own = Target::Post("Df_H64Tul-0".into());
        let sign_in = url::Url::parse("https://www.instagram.com/accounts/login/").unwrap();
        let page = recorded_page("post-Df_H64Tul-0.html.gz", "Df_H64Tul-0");
        let doc = post_card(base.clone(), &own, &no_url, &page, &sign_in);
        assert!(doc.shape_only);
        assert_eq!(doc.post, None);
        let at_root = url::Url::parse(&own.root()).unwrap();
        let doc = post_card(base, &own, &no_url, &page, &at_root);
        assert!(!doc.shape_only);
        assert_eq!(doc.attributes["author_name"], "Motorsport");
    }

    /// A post link is read: its page is asked, and the card comes from it.
    #[tokio::test(start_paused = true)]
    async fn a_post_link_reads_its_page() {
        let post = "https://www.instagram.com/p/Df_H64Tul-0/";
        let body = crate::sources::fixture::read("instagram", "post-Df_H64Tul-0.html.gz");
        let (egress, recorded) =
            crate::sources::fixture::egress(vec![(post, 200, "text/html", body)]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let doc = Instagram
            .resolve(&cx, "https://instagram.com/p/Df_H64Tul-0?igsh=x")
            .await
            .unwrap();
        assert_eq!(recorded.asked(), vec![post.to_owned()]);
        assert_eq!(doc.status, crate::model::Status::Ok);
        assert_eq!(doc.source_root.as_deref(), Some(post));
        assert_eq!(doc.attributes["author_name"], "Motorsport");
        assert!(doc.image.is_some());
        let post = doc.post.unwrap();
        assert!(post.author.avatar.is_some());
        assert_eq!(
            (post.media[0].width, post.media[0].height),
            (Some(1080), Some(1343))
        );
    }

    /// A reel withheld where the request came from (451) is not a reel that is gone: the blocked
    /// card, not `missing`.
    #[tokio::test(start_paused = true)]
    async fn a_withheld_reel_is_blocked_not_missing() {
        let reel = "https://www.instagram.com/reel/C2vXx0yPvYq/";
        let (egress, _) = crate::sources::fixture::egress(vec![(
            reel,
            451,
            "text/html",
            b"<html><title>Unavailable</title></html>".to_vec(),
        )]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let doc = Instagram.resolve(&cx, reel).await.unwrap();
        crate::sources::kit::checked_doc(&Instagram, &doc);
        assert_eq!(doc.status, crate::model::Status::Ok);
        assert_eq!(doc.type_name, "VideoObject");
        assert_eq!(doc.attributes["blocked"], "true");
        assert_eq!(doc.source_root.as_deref(), Some(reel));
    }

    #[test]
    fn a_profile_from_tags_or_without_them() {
        let base = ResourceMeta::new("https://www.instagram.com/instagram/", "instagram", 3600);
        let shown = OpenGraph {
            title: Some("Instagram (@instagram) • Instagram photos and videos".into()),
            description: Some(
                "700M Followers, 100 Following, 8,000 Posts - See Instagram photos and videos from Instagram (@instagram)".into(),
            ),
            image: Some("https://example.com/avatar.jpg".into()),
            ..OpenGraph::default()
        };
        let doc = profile_card(base.clone(), "instagram", &shown);
        crate::sources::kit::checked_doc(&Instagram, &doc);
        assert_eq!(doc.type_name, "Person");
        assert_eq!(doc.name.as_deref(), Some("Instagram"));
        assert_eq!(doc.attributes["handle"], "instagram");
        assert_eq!(doc.image.as_deref(), Some("https://example.com/avatar.jpg"));
        let doc = profile_card(base.clone(), "someone", &shown);
        assert_eq!(doc.name.as_deref(), Some("Profile on instagram.com"));
        let doc = profile_card(base, "instagram", &OpenGraph::default());
        assert_eq!(doc.name.as_deref(), Some("Profile on instagram.com"));
        assert_eq!(doc.attributes["handle"], "instagram");
    }
}
