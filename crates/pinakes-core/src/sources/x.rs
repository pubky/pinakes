//! X (Twitter) posts and profiles. A post comes from X's syndication endpoint
//! (`cdn.syndication.twimg.com`, the one X's own embeds and react-tweet read): its text with its
//! links, author, avatar, photos, videos, quoted post and counts. When that endpoint gives no post,
//! X's oEmbed endpoint (`publish.x.com`) gives its text, author and date. A profile comes from its
//! page's Open Graph tags: name, bio and avatar. No key, no account. Every spelling (twitter.com,
//! mobile., a photo's address) is one resource at `https://x.com/{handle}[/status/{id}]`.
use super::{
    social::{self, Oembed, Page, Shape},
    text, web_url, Context, Example, Source,
};
use crate::{
    model::ResourceMeta,
    post::{self, Author, Counts, EntityKind, Media, MediaKind, Post},
    resolver::egress::FetchOptions,
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use serde_json::Value;

pub struct X;

const SITE: &str = "x.com";
const OEMBED: &str = "https://publish.x.com/oembed?omit_script=true&dnt=true";
const SYNDICATION: &str = "https://cdn.syndication.twimg.com/tweet-result";
/// The features react-tweet asks the syndication endpoint for (its `fetchTweet`).
const FEATURES: &str = "tfw_timeline_list:;tfw_follower_count_sunset:true;tfw_tweet_edit_backend:on;tfw_refsrc_session:on;tfw_fosnr_soft_interventions_enabled:on;tfw_show_birdwatch_pivots_enabled:on;tfw_show_business_verified_badge:on;tfw_duplicate_scribes_to_settings:on;tfw_use_profile_image_shape_enabled:on;tfw_show_blue_verified_badge:on;tfw_legacy_timeline_sunset:true;tfw_show_gov_verified_badge:on;tfw_show_business_affiliate_badge:on;tfw_tweet_edit_frontend:on";
const EMBED_ORIGIN: &str = "https://platform.twitter.com";
const EMBED_REFERER: &str = "https://platform.twitter.com/";
/// The shorter side of the largest video Pinakes names to play (720p).
const VIDEO_MAX: u32 = 720;

/// The token a read of post `id` from the syndication endpoint carries, as react-tweet makes it:
/// `((id / 1e15) * π).toString(36)` with every `0` and the point left out.
pub fn token(id: &str) -> String {
    let value = id.parse::<f64>().unwrap_or(0.0) / 1e15 * std::f64::consts::PI;
    radix36(value)
        .chars()
        .filter(|c| !matches!(c, '0' | '.'))
        .collect()
}

/// A non-negative finite number in base 36 as JavaScript's `Number.prototype.toString(36)`
/// writes it: V8's `DoubleToRadixCString`, the shortest fraction that reads back as the number.
fn radix36(value: f64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    const RADIX: f64 = 36.0;
    if !value.is_finite() || value < 0.0 {
        return String::new();
    }
    let mut integer = value.floor();
    let mut fraction = value - integer;
    // Half the distance to the next number: the digits stop once they say no more than that.
    let mut delta = (0.5 * (f64::from_bits(value.to_bits() + 1) - value)).max(f64::from_bits(1));
    let mut digits: Vec<u8> = vec![];
    if fraction >= delta {
        loop {
            fraction *= RADIX;
            delta *= RADIX;
            let digit = fraction as u8;
            digits.push(digit);
            fraction -= f64::from(digit);
            if (fraction > 0.5 || (fraction == 0.5 && digit & 1 == 1)) && fraction + delta > 1.0 {
                // Round up, carrying through the digits that were the last one.
                loop {
                    match digits.pop() {
                        None => {
                            integer += 1.0;
                            break;
                        }
                        Some(d) if d + 1 < 36 => {
                            digits.push(d + 1);
                            break;
                        }
                        Some(_) => {}
                    }
                }
                break;
            }
            if fraction < delta {
                break;
            }
        }
    }
    // The integer's digits; those past a double's precision are zeros.
    let exponent = |x: f64| ((x.to_bits() >> 52) & 0x7ff) as i32 - 1075;
    let mut whole: Vec<u8> = vec![];
    while exponent(integer / RADIX) > 0 {
        integer /= RADIX;
        whole.push(b'0');
    }
    loop {
        let remainder = integer % RADIX;
        whole.push(DIGITS[remainder as usize]);
        integer = (integer - remainder) / RADIX;
        if integer <= 0.0 {
            break;
        }
    }
    whole.reverse();
    let mut out = String::from_utf8(whole).expect("ASCII digits");
    if !digits.is_empty() {
        out.push('.');
        out.extend(digits.iter().map(|&d| char::from(DIGITS[usize::from(d)])));
    }
    out
}

/// A number formatted as JavaScript's `String(value)` (ECMAScript `Number::toString`, radix 10)
/// for finite numbers.
fn js_number_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if !value.is_finite() {
        return if value.is_sign_negative() {
            "-Infinity".into()
        } else {
            "Infinity".into()
        };
    }
    if value == 0.0 {
        return "0".into();
    }
    if value < 0.0 {
        return format!("-{}", js_number_string(-value));
    }
    // `serde_json` formats finite floats using `zmij`, giving the shortest decimal
    // representation that parses back to `value`.
    let raw = serde_json::to_string(&value).expect("finite f64");
    let (mantissa, exp) = match raw.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<isize>().expect("valid exponent")),
        None => (raw.as_str(), 0),
    };
    let dot = mantissa.find('.').unwrap_or(mantissa.len());
    let mut digits = String::with_capacity(mantissa.len());
    for b in mantissa.bytes() {
        if b != b'.' {
            digits.push(char::from(b));
        }
    }
    let leading_zeros = digits.bytes().take_while(|&b| b == b'0').count();
    let trimmed = digits[leading_zeros..].trim_end_matches('0');
    if trimmed.is_empty() {
        return "0".into();
    }
    let n = dot as isize + exp - leading_zeros as isize;
    let k = trimmed.len() as isize;
    if k <= n && n <= 21 {
        let mut out = String::with_capacity(n as usize);
        out.push_str(trimmed);
        for _ in 0..(n - k) {
            out.push('0');
        }
        out
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &trimmed[..n as usize], &trimmed[n as usize..])
    } else if -6 < n && n <= 0 {
        let mut out = String::with_capacity(2 + (-n) as usize + trimmed.len());
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(trimmed);
        out
    } else {
        let mut out = String::with_capacity(trimmed.len() + 8);
        out.push_str(&trimmed[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&trimmed[1..]);
        }
        out.push('e');
        if n > 0 {
            out.push('+');
        }
        out.push_str(&(n - 1).to_string());
        out
    }
}

/// Deterministic hash seed (`S(id)` in X's `embed.Tweet.js`).
fn syndication_seed(id: &str) -> u32 {
    let mut a: u32 = 9;
    for unit in id.encode_utf16() {
        a = (a ^ u32::from(unit)).wrapping_mul(387_420_489);
    }
    a ^ (a >> 9)
}

/// Deterministic `mulberry32` PRNG (`w(seed)` in X's `embed.Tweet.js`).
struct Mulberry32 {
    state: u32,
}

impl Mulberry32 {
    fn new(seed: u32) -> Self {
        Self { state: seed }
    }
    fn next_f64(&mut self) -> f64 {
        self.state = self.state.wrapping_add(1_831_565_813);
        let mut t = self.state;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }
    fn next_byte(&mut self) -> u8 {
        (self.next_f64() * 256.0).floor() as u8
    }
}

/// Deterministic extra query parameters X's embed widget (`embed.Tweet.js`) appends to
/// `/tweet-result` for post `id`.
pub fn extra_params(id: &str) -> Vec<(String, String)> {
    let mut rng = Mulberry32::new(syndication_seed(id));
    let scale = |e: u8, min: f64, max: f64| -> f64 {
        let raw = (f64::from(e) / 255.0) * (max - min) + min;
        (raw * 100.0).round() / 100.0
    };
    let id_num = id.parse::<f64>().unwrap_or(0.0);
    let mut out = Vec::new();
    let mut b = 0usize;
    while (b as f64) < scale(rng.next_byte(), 4.0, 10.0) {
        let key: String = radix36(rng.next_f64()).chars().skip(2).take(6).collect();
        let mult = f64::from(rng.next_byte());
        let tail = scale(rng.next_byte(), 7.0, 15.0).trunc() as usize;
        let full = js_number_string(id_num * mult);
        let d = full[full.len().saturating_sub(tail)..]
            .split('e')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("-1");
        let rev: String = d.chars().rev().filter(|&c| c != '0').collect();
        let rev_num = if rev.is_empty() {
            0.0
        } else {
            rev.parse::<f64>().unwrap_or(f64::NAN)
        };
        let val = radix36(rev_num * std::f64::consts::PI).replacen('.', "8", 1);
        out.push((key, val));
        b += 1;
    }
    out
}

/// The address of a read of post `id` from the syndication endpoint, with react-tweet's `token`
/// and the deterministic extra query parameters X's embed widget sends.
pub fn syndication_url(id: &str) -> String {
    let mut url = url::Url::parse(SYNDICATION).expect("static URL");
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("id", id)
            .append_pair("lang", "en")
            .append_pair("features", FEATURES)
            .append_pair("token", &token(id));
        for (k, v) in extra_params(id) {
            pairs.append_pair(&k, &v);
        }
    }
    url.into()
}

fn syndication_options() -> FetchOptions {
    FetchOptions {
        headers: vec![
            ("Origin", EMBED_ORIGIN.into()),
            ("Referer", EMBED_REFERER.into()),
        ],
        ..FetchOptions::json()
    }
}

/// The syndication endpoint's answer for post `id`, when it names that post (`__typename`
/// `Tweet`). Any other answer (no such post, a tombstone for one X does not show, a refusal, an
/// access wall, an answer that is not JSON or whose content type the fetch refuses) is `None`:
/// the oEmbed endpoint is asked instead. A read that failed (a timeout, a failed connection, name
/// lookup or TLS handshake, an answer cut short or past its size cap) fails, and a rate limit or
/// a server error waits (`RetryLater`), so a stored card stays as it is: a failed read is never
/// "no such post".
async fn syndicated(cx: &Context<'_>, id: &str) -> Result<Option<Value>> {
    let fetched = match cx
        .egress
        .fetch_with(&syndication_url(id), &syndication_options())
        .await
    {
        Ok(fetched) => fetched,
        // A wall, or an answer the egress refuses (its content type, the operator's policy), is
        // an answer that names no post: oEmbed is asked.
        Err(e) if crate::resolver::refusal(&e) => {
            let class = crate::resolver::error_class(&e);
            tracing::debug!(
                class,
                "X's syndication endpoint named no post; oEmbed is asked"
            );
            return Ok(None);
        }
        // Every other failure (a wait, a read that got no answer, a TLS or protocol failure, a
        // body cut short or past its size cap) says nothing about the post: the read fails and a
        // stored card stays, as on every route.
        Err(e) => return Err(e),
    };
    super::retry(&fetched)?;
    if fetched.status != 200 {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<Value>(&fetched.body)
        .ok()
        .filter(|v| v["__typename"] == "Tweet" && v["id_str"] == id))
}

/// `&lt;`, `&gt;` and `&amp;`, as X escapes them in a post's text, as the characters.
fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// A pair of code point offsets (`indices`, `display_text_range`).
fn indices(v: &Value) -> Option<(usize, usize)> {
    let a = v[0].as_u64()? as usize;
    let b = v[1].as_u64()? as usize;
    (a <= b).then_some((a, b))
}

/// A post's text as X shows it, from a syndication answer: the part `display_text_range` names
/// (code points), up to its first photo's or video's link, which is never shown; each link shown
/// as X shows it (`display_url`) and linked to where it goes (`expanded_url`), each mention,
/// hashtag and cashtag linked to its page.
fn post_text(v: &Value) -> (String, Vec<post::Entity>) {
    let chars: Vec<char> = v["text"].as_str().unwrap_or_default().chars().collect();
    let (start, mut end) = indices(&v["display_text_range"]).unwrap_or((0, chars.len()));
    end = end.min(chars.len());
    let entities = &v["entities"];
    for media in entities["media"].as_array().into_iter().flatten() {
        if let Some((at, _)) = indices(&media["indices"]) {
            end = end.min(at.max(start));
        }
    }
    let start = start.min(end);
    let slice = |a: usize, b: usize| unescape(&chars[a..b].iter().collect::<String>());
    let mut spans: Vec<(usize, usize, EntityKind, String, String)> = vec![];
    for (key, kind) in [
        ("hashtags", EntityKind::Hashtag),
        ("symbols", EntityKind::Hashtag),
        ("user_mentions", EntityKind::Mention),
        ("urls", EntityKind::Url),
    ] {
        for e in entities[key].as_array().into_iter().flatten() {
            let Some((a, b)) = indices(&e["indices"]).filter(|(_, b)| *b <= end) else {
                continue;
            };
            let (shown, href) = match key {
                "hashtags" => (
                    slice(a, b),
                    text(&e["text"]).map(|t| format!("https://x.com/hashtag/{t}")),
                ),
                "symbols" => (
                    slice(a, b),
                    text(&e["text"]).map(|t| format!("https://x.com/search?q=%24{t}")),
                ),
                "user_mentions" => (
                    slice(a, b),
                    text(&e["screen_name"])
                        .filter(|h| handle(h))
                        .map(|h| format!("https://x.com/{h}")),
                ),
                _ => (
                    text(&e["display_url"]).unwrap_or_else(|| slice(a, b)),
                    text(&e["expanded_url"]),
                ),
            };
            if let Some(href) = href {
                spans.push((a, b, kind, shown, href));
            }
        }
    }
    spans.sort_by_key(|s| (s.0, s.1));
    let mut out = post::Text::default();
    let mut at = start;
    for (a, b, kind, shown, href) in spans {
        if a < at || a >= b {
            continue;
        }
        out.push(&slice(at, a));
        out.link(kind, &shown, &href);
        at = b;
    }
    out.push(&slice(at, end));
    out.finish()
}

/// A photo's address at X's `medium` size (`…/media/{name}?format=jpg&name=medium`).
fn photo_url(still: &str) -> String {
    let Ok(mut url) = url::Url::parse(still) else {
        return still.to_owned();
    };
    let Some((path, extension)) = url
        .path()
        .rsplit_once('.')
        .map(|(p, e)| (p.to_owned(), e.to_owned()))
    else {
        return still.to_owned();
    };
    if extension.contains('/') {
        return still.to_owned();
    }
    url.set_path(&path);
    url.query_pairs_mut()
        .clear()
        .append_pair("format", &extension)
        .append_pair("name", "medium");
    url.into()
}

/// The MP4 to play of a video's variants: the best one (by its size in its address, then its
/// bitrate) whose shorter side is at most 720 pixels, else the smallest. A GIF's one MP4 names no
/// size.
fn best_mp4(variants: &Value) -> Option<String> {
    let size = |url: &str| {
        url.split('/').find_map(|part| {
            let (w, h) = part.split_once('x')?;
            Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
        })
    };
    let mut mp4: Vec<(Option<u32>, u64, String)> = variants
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["content_type"] == "video/mp4")
        .filter_map(|v| {
            let url = text(&v["url"]).filter(|u| u.starts_with("https://"))?;
            let short = size(&url).map(|(w, h)| w.min(h));
            Some((short, v["bitrate"].as_u64().unwrap_or(0), url))
        })
        .collect();
    mp4.sort_by_key(|(short, bitrate, _)| (short.unwrap_or(0), *bitrate));
    mp4.iter()
        .rev()
        .find(|(short, _, _)| short.is_none_or(|s| s <= VIDEO_MAX))
        .or(mp4.first())
        .map(|(_, _, url)| url.clone())
}

/// A post's photos and videos from a syndication answer (`mediaDetails`).
fn post_media(v: &Value) -> Vec<Media> {
    v["mediaDetails"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let still = text(&m["media_url_https"])?;
            let dimension = |key: &str| {
                m["original_info"][key]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
            };
            let size = (dimension("width"), dimension("height"));
            let alt = text(&m["ext_alt_text"]);
            let available = m["ext_media_availability"]["status"]
                .as_str()
                .is_none_or(|s| s.eq_ignore_ascii_case("available"));
            let video = || best_mp4(&m["video_info"]["variants"]).filter(|_| available);
            match m["type"].as_str()? {
                "photo" => Some(Media::photo(photo_url(&still), size.0, size.1, alt)),
                "video" => Some(Media::video(
                    MediaKind::Video,
                    still,
                    video(),
                    "video/mp4",
                    size,
                    alt,
                )),
                "animated_gif" => Some(Media::video(
                    MediaKind::Gif,
                    still,
                    video(),
                    "video/mp4",
                    size,
                    alt,
                )),
                _ => None,
            }
        })
        .collect()
}

/// The post a syndication answer names, with the post it quotes when `quoted` (a quoted post
/// carries none of its own).
fn syndicated_post(v: &Value, quoted: bool) -> Option<Post> {
    let user = &v["user"];
    let screen = text(&user["screen_name"]).filter(|h| handle(h))?;
    let id = text(&v["id_str"]).filter(|i| social::numeric(i))?;
    let (body, entities) = post_text(v);
    let verified_type = text(&user["verified_type"])
        .map(|t| t.to_ascii_lowercase())
        .or_else(|| {
            (user["is_blue_verified"] == true || user["verified"] == true).then(|| "blue".into())
        });
    Some(Post {
        network: "x".into(),
        url: format!("https://x.com/{}/status/{id}", screen.to_ascii_lowercase()),
        author: Author {
            name: text(&user["name"]),
            handle: Some(screen.clone()),
            avatar: text(&user["profile_image_url_https"]),
            verified: Some(verified_type.is_some()),
            url: Some(format!("https://x.com/{screen}")),
            verified_type,
            avatar_shape: text(&user["profile_image_shape"]).map(|s| s.to_ascii_lowercase()),
        },
        text: body,
        entities,
        published: post::time(&v["created_at"]),
        media: post_media(v),
        quoted: v
            .get("quoted_tweet")
            .filter(|q| quoted && q.is_object())
            .and_then(|q| syndicated_post(q, false))
            .map(Box::new),
        counts: Counts::now(
            v["favorite_count"].as_u64(),
            v["conversation_count"]
                .as_u64()
                .or_else(|| v["reply_count"].as_u64()),
            v["retweet_count"].as_u64(),
        ),
        language: text(&v["lang"]).filter(|l| l != "und" && l != "zxx" && l != "qme"),
        content_warning: None,
        sensitive: v["possibly_sensitive"] == true,
    })
}

/// The card of a post from its syndication answer: its `post`, and from it the fields older
/// clients read (name, description, the first photo as `image`, the facts).
pub fn syndicated_card(doc: ResourceMeta, id: &str, v: &Value) -> Result<ResourceMeta> {
    let post = syndicated_post(v, true).context("X's answer names no post")?;
    anyhow::ensure!(
        post.url.ends_with(&format!("/status/{id}")),
        "X answered for another post"
    );
    let mut doc = Shape::Post.card(doc, SITE);
    let author = post.author.handle.as_ref().map(|h| h.to_ascii_lowercase());
    let by = post.author.name.clone().or_else(|| author.clone());
    social::post_text(&mut doc, &post.text, by.as_deref());
    social::fact(&mut doc, "author", author.clone());
    social::fact(&mut doc, "author_name", post.author.name.clone());
    social::fact(
        &mut doc,
        "published",
        post.published.map(|t| t.date_naive().to_string()),
    );
    doc.image = post.first_image();
    doc.source_root = author.map(|a| format!("https://x.com/{a}/status/{id}"));
    doc.post = Some(post);
    Ok(doc)
}

/// When post `id` was published, from the time its ID carries (X's IDs since late 2010:
/// milliseconds since X's epoch in the bits above the 22nd); `None` for an older ID.
fn id_time(id: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let id: u64 = id.parse().ok()?;
    (id > 1_000_000_000_000_000)
        .then(|| chrono::DateTime::from_timestamp_millis(((id >> 22) + 1_288_834_974_657) as i64))
        .flatten()
}
/// First path segments that are X's own pages, never a handle.
const RESERVED: &[&str] = &[
    "about",
    "compose",
    "explore",
    "hashtag",
    "home",
    "i",
    "intent",
    "login",
    "messages",
    "notifications",
    "privacy",
    "search",
    "settings",
    "share",
    "signup",
    "tos",
];

/// A handle: 1–15 letters, digits and underscores.
fn handle(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 15
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// What an X link names: a profile, or a post (with its author when the link spells one).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Profile(String),
    Post { author: Option<String>, id: String },
}

impl Target {
    /// `https://x.com/{handle}`, `/{handle}/status/{id}` (with anything after, a photo's
    /// number), `/i/web/status/{id}` or `/i/status/{id}`, on x.com, twitter.com and their www.
    /// and mobile. hosts. `i` is X's own path, never a handle: a post under it has no author.
    pub fn of_uri(uri: &str) -> Option<Self> {
        let url = super::kit::web_url(uri)?;
        if !matches!(
            url.host_str()?,
            "x.com"
                | "www.x.com"
                | "mobile.x.com"
                | "twitter.com"
                | "www.twitter.com"
                | "mobile.twitter.com"
        ) {
            return None;
        }
        let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
        match segments.as_slice() {
            ["i", "web", "status", id, ..] | ["i", "status", id, ..] if social::numeric(id) => {
                Some(Self::Post {
                    author: None,
                    id: (*id).to_owned(),
                })
            }
            [user, "status", id, ..]
                if handle(user) && !user.eq_ignore_ascii_case("i") && social::numeric(id) =>
            {
                Some(Self::Post {
                    author: Some(user.to_ascii_lowercase()),
                    id: (*id).to_owned(),
                })
            }
            [user] if handle(user) && !RESERVED.contains(&user.to_ascii_lowercase().as_str()) => {
                Some(Self::Profile(user.to_ascii_lowercase()))
            }
            _ => None,
        }
    }
    /// The one address of the object, when the link spells enough for it.
    pub fn root(&self) -> Option<String> {
        match self {
            Self::Profile(handle) => Some(format!("https://x.com/{handle}")),
            Self::Post {
                author: Some(author),
                id,
            } => Some(format!("https://x.com/{author}/status/{id}")),
            Self::Post { author: None, .. } => None,
        }
    }
}

/// The handle an `author_url` (`https://x.com/jack`) names.
fn author_of(v: &Value) -> Option<String> {
    let url = web_url(v["author_url"].as_str()?)?;
    let handle = url.path_segments()?.next()?.to_ascii_lowercase();
    super::social::handle(&handle, 15).then_some(handle)
}

/// The card of a post from its oEmbed answer: the text of the quoted post and the date it
/// names. Run under a parse slot (`html::blocking`): the answer's `html` is parsed.
pub fn post_card(mut doc: ResourceMeta, id: &str, v: &Value) -> Result<ResourceMeta> {
    let url = text(&v["url"]).context("the oEmbed answer names no post")?;
    anyhow::ensure!(
        url.ends_with(&format!("/status/{id}")),
        "X answered for another post"
    );
    let author = author_of(v);
    doc = Shape::Post.card(doc, SITE);
    let html = crate::resolver::html::fragment(v["html"].as_str().unwrap_or_default())?;
    let select = |s: &str| scraper::Selector::parse(s).expect("static selector");
    let body = post_body(html.select(&select("blockquote > p")));
    let by = text(&v["author_name"]).or_else(|| author.clone());
    social::post_text(&mut doc, &body, by.as_deref());
    let published = html
        .select(&select("blockquote > a"))
        .next_back()
        .map(|a| a.text().collect::<String>())
        .and_then(|date| chrono::NaiveDate::parse_from_str(date.trim(), "%B %d, %Y").ok())
        .map(|date| date.to_string());
    social::fact(&mut doc, "author", author.clone());
    social::fact(&mut doc, "author_name", text(&v["author_name"]));
    social::fact(&mut doc, "published", published);
    // What oEmbed gives of the post: its text, author and time (from its ID).
    let page = match &author {
        Some(author) => format!("https://x.com/{author}/status/{id}"),
        None => format!("https://x.com/i/web/status/{id}"),
    };
    doc.post = Some(Post {
        network: "x".into(),
        url: page,
        author: Author {
            name: text(&v["author_name"]),
            handle: author.clone(),
            url: author.as_ref().map(|a| format!("https://x.com/{a}")),
            ..Author::default()
        },
        text: body,
        published: id_time(id),
        ..Post::default()
    });
    if let Some(author) = author {
        doc.source_root = Some(format!("https://x.com/{author}/status/{id}"));
    }
    Ok(doc)
}

/// A post's text from the paragraphs of its oEmbed `blockquote`: line breaks (`<br>`) and
/// paragraphs kept (`social::html_lines`), without the links X appends to the text for the
/// post's photos and videos (`pic.twitter.com/…`, `pic.x.com/…`): the post shows its media, not
/// that link.
fn post_body<'a>(paragraphs: impl Iterator<Item = scraper::ElementRef<'a>>) -> String {
    let mut text = paragraphs
        .map(|p| social::lines(&social::html_lines(p)))
        .collect::<Vec<_>>()
        .join("\n\n");
    loop {
        let kept = text.trim_end();
        let last = kept.rfind(char::is_whitespace).map_or(0, |at| {
            at + kept[at..].chars().next().map_or(1, char::len_utf8)
        });
        let media = ["pic.twitter.com/", "pic.x.com/"]
            .iter()
            .any(|host| kept[last..].starts_with(host));
        if !media {
            break;
        }
        text.truncate(last);
    }
    text.trim_end().to_owned()
}

/// The card of a profile from its page: the name and handle its Open Graph title carries
/// (`Name (@handle) on X`), its bio and its avatar.
pub fn profile_card(doc: ResourceMeta, handle: &str, page: &ResourceMeta) -> ResourceMeta {
    let mut doc = Shape::Profile.card(doc, SITE);
    let (name, titled) = page
        .name
        .as_deref()
        .map(social::name_and_handle)
        .unwrap_or_default();
    if titled.is_some_and(|t| t.eq_ignore_ascii_case(handle)) {
        social::take(&mut doc, page);
        doc.name = name.or(doc.name);
    }
    social::fact(&mut doc, "handle", Some(handle.to_owned()));
    doc
}

#[async_trait]
impl Source for X {
    fn name(&self) -> &'static str {
        "x"
    }
    fn site(&self, _uri: &str) -> Option<&'static str> {
        Some("X")
    }
    fn e2e(&self) -> Option<super::E2e> {
        use super::{E2e, E2eAnswer, E2eSample};
        Some(E2e {
            samples: &[
                E2eSample {
                    kind: "x",
                    uri: "https://x.com/jack/status/20",
                    card_type: "SocialMediaPosting",
                    group_with: None,
                },
                E2eSample {
                    kind: "x_profile",
                    uri: "https://x.com/X",
                    card_type: "Person",
                    group_with: None,
                },
            ],
            answers: &[
                E2eAnswer {
                    host: "cdn.syndication.twimg.com",
                    path: "/tweet-result",
                    query: &[("id", "20")],
                    header: Some("origin"),
                    content_type: "application/json",
                    file: "syndication-20.json",
                },
                E2eAnswer {
                    host: "publish.x.com",
                    path: "/oembed",
                    query: &[("url", "https://x.com/jack/status/20")],
                    header: None,
                    content_type: "application/json",
                    file: "oembed-jack-20.json",
                },
                E2eAnswer {
                    host: "x.com",
                    path: "/x",
                    query: &[],
                    header: None,
                    content_type: "text/html",
                    file: "profile-x.html.gz",
                },
            ],
        })
    }
    fn reads(&self, uri: &str) -> bool {
        Target::of_uri(uri).is_some()
    }
    fn alias_root(&self, uri: &str) -> Option<String> {
        let root = Target::of_uri(uri)?.root()?;
        let (_, normalized, _) = crate::model::identity(uri).ok()?;
        (root != normalized).then_some(root)
    }
    fn facts(&self) -> &'static [&'static str] {
        &["author", "author_name", "published", "handle", "blocked"]
    }
    fn social_link(&self, uri: &str) -> Option<bool> {
        // A post and a profile both are.
        Target::of_uri(uri).map(|_| true)
    }
    fn social(&self, doc: &ResourceMeta) -> bool {
        // A post, and a profile (its bio is its author's own text).
        matches!(doc.type_name.as_str(), "SocialMediaPosting" | "Person")
    }
    fn examples(&self) -> &'static [Example] {
        &[
            Example {
                uri: "https://x.com/jack/status/20",
                card_type: "SocialMediaPosting",
            },
            Example {
                uri: "https://x.com/X",
                card_type: "Person",
            },
        ]
    }
    async fn resolve(&self, cx: &Context<'_>, uri: &str) -> Result<ResourceMeta> {
        let target = Target::of_uri(uri).context("not an X link")?;
        let doc = cx.card(uri, self);
        let mut doc = match &target {
            Target::Post { author, id } => {
                let link = match author {
                    Some(author) => format!("https://x.com/{author}/status/{id}"),
                    None => format!("https://x.com/i/web/status/{id}"),
                };
                if let Some(v) = syndicated(cx, id).await? {
                    syndicated_card(doc, id, &v)?
                } else {
                    match social::oembed(cx, OEMBED, &link).await? {
                        Oembed::Found(v) => {
                            let id = id.clone();
                            crate::resolver::html::blocking(move || post_card(doc, &id, &v))
                                .await??
                        }
                        Oembed::Missing => cx.missing(uri, self),
                        Oembed::Blocked => social::blocked(doc, Shape::Post, SITE),
                    }
                }
            }
            Target::Profile(handle) => {
                match social::page(cx, &format!("https://x.com/{handle}")).await? {
                    // Only the profile's own page names it: a fetch that ended at another
                    // address read another page.
                    Page::Read { doc: page, url }
                        if Target::of_uri(url.as_str()).as_ref() == Some(&target) =>
                    {
                        profile_card(doc, handle, &page)
                    }
                    Page::Read { .. } => {
                        let mut doc = Shape::Profile.card(doc, SITE);
                        social::fact(&mut doc, "handle", Some(handle.clone()));
                        social::shape_only(doc)
                    }
                    Page::Missing => cx.missing(uri, self),
                    Page::Blocked => social::blocked(doc, Shape::Profile, SITE),
                }
            }
        };
        if doc.source_root.is_none() {
            doc.source_root = target.root();
        }
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(file: &str) -> Vec<u8> {
        crate::sources::fixture::read("x", file)
    }

    /// A profile takes its name only from its own page: the same recorded page, whose title names
    /// the handle the link does, gives the plain card when the fetch ended at another address.
    #[tokio::test(start_paused = true)]
    async fn a_profile_is_named_from_its_own_page_only() {
        let own = "https://x.com/jack";
        let elsewhere = "https://x.com/explore";
        let page = read("own-page-profile-x.html.gz");
        let read_at = |ended_at: &'static str| {
            let page = page.clone();
            async move {
                let mut routes = vec![(ended_at, 200, "text/html", page)];
                if ended_at != own {
                    routes.push((own, 302, "text/html", ended_at.as_bytes().to_vec()));
                }
                let (egress, _) = crate::sources::fixture::egress(routes);
                let cx = Context {
                    egress: &egress,
                    ttl: 3600,
                };
                X.resolve(&cx, own).await.unwrap()
            }
        };
        let doc = read_at(own).await;
        crate::sources::kit::checked_doc(&X, &doc);
        assert_eq!(doc.name.as_deref(), Some("jack"));
        assert!(doc.description.is_some());
        let doc = read_at(elsewhere).await;
        crate::sources::kit::checked_doc(&X, &doc);
        assert_eq!(doc.status, crate::model::Status::Ok);
        assert_eq!(doc.name.as_deref(), Some("Profile on x.com"));
        assert_eq!((doc.description, doc.image), (None, None));
        assert_eq!(doc.attributes["handle"], "jack");
    }

    #[test]
    fn addresses() {
        for (uri, target) in [
            (
                "https://x.com/jack/status/20",
                Target::Post {
                    author: Some("jack".into()),
                    id: "20".into(),
                },
            ),
            (
                "https://twitter.com/Jack/status/20/photo/1",
                Target::Post {
                    author: Some("jack".into()),
                    id: "20".into(),
                },
            ),
            (
                "https://mobile.twitter.com/i/web/status/20",
                Target::Post {
                    author: None,
                    id: "20".into(),
                },
            ),
            ("https://x.com/X", Target::Profile("x".into())),
            ("https://www.x.com/jack/", Target::Profile("jack".into())),
        ] {
            assert_eq!(Target::of_uri(uri), Some(target), "{uri}");
        }
        for uri in [
            "https://x.com/home",
            "https://x.com/i/lists/1",
            "https://x.com/search?q=x",
            "https://x.com/jack/status/abc",
            "https://x.com/jack/likes",
            "https://x.com/a_handle_that_is_too_long",
            "https://example.com/jack/status/20",
        ] {
            assert_eq!(Target::of_uri(uri), None, "{uri}");
        }
        assert_eq!(
            X.alias_root("https://twitter.com/Jack/status/20/photo/1")
                .as_deref(),
            Some("https://x.com/jack/status/20")
        );
        assert_eq!(X.alias_root("https://x.com/jack/status/20"), None);
        assert_eq!(X.alias_root("https://x.com/i/web/status/20"), None);
    }

    /// `i` is X's own path, never a handle: `/i/status/{id}` names a post without its author,
    /// and no root is spelled from it.
    #[test]
    fn a_post_under_i_has_no_author() {
        assert_eq!(
            Target::of_uri("https://x.com/i/status/20"),
            Some(Target::Post {
                author: None,
                id: "20".into(),
            })
        );
        assert_eq!(
            X.alias_root("https://twitter.com/i/status/20/photo/1"),
            None
        );
        assert_eq!(Target::of_uri("https://x.com/I/status/20"), None);
    }

    #[test]
    fn a_post_from_its_oembed_answer() {
        let v: Value = serde_json::from_slice(&read("oembed-jack-20.json")).unwrap();
        let base = ResourceMeta::new("https://twitter.com/jack/status/20", "x", 3600);
        let doc = post_card(base.clone(), "20", &v).unwrap();
        crate::sources::kit::checked_doc(&X, &doc);
        assert_eq!(doc.type_name, "SocialMediaPosting");
        assert_eq!(doc.name.as_deref(), Some("just setting up my twttr"));
        assert_eq!(doc.attributes["author"], "jack");
        assert_eq!(doc.attributes["author_name"], "jack");
        assert_eq!(doc.attributes["published"], "2006-03-21");
        assert_eq!(doc.site, "x.com");
        assert_eq!(
            doc.source_root.as_deref(),
            Some("https://x.com/jack/status/20")
        );
        assert!(post_card(base, "21", &v).is_err());
    }

    /// A post's line breaks stay in its description (`<br>` a line, `<br><br>` a blank line), its
    /// name is one line, and the `pic.twitter.com` link X appends for its photo is left out.
    #[test]
    fn a_post_keeps_its_line_breaks_without_the_photo_link() {
        let v: Value =
            serde_json::from_slice(&read("oembed-joenakamoto-2119830751713829276.json")).unwrap();
        let base = ResourceMeta::new(
            "https://x.com/joenakamoto/status/2119830751713829276",
            "x",
            3600,
        );
        let doc = post_card(base, "2119830751713829276", &v).unwrap();
        crate::sources::kit::checked_doc(&X, &doc);
        let description = doc.description.as_deref().unwrap();
        assert_eq!(
            description,
            "this guy has been on a rampage trying to dunk on me for saying bitcoin is dying in el \
             salvador\n\nwhen his own viral post from just 3 months ago concludes with the exact \
             same thing"
        );
        let name = doc.name.as_deref().unwrap();
        assert!(name.starts_with("this guy has been on a rampage"));
        assert!(!name.contains('\n') && !name.contains("pic.twitter.com"));
        assert_eq!(doc.attributes["published"], "2026-11-09");
    }

    /// Only the media links at the end go: one in the text stays, and a post of a photo alone is
    /// named by its author.
    #[test]
    fn only_trailing_media_links_are_left_out() {
        let body = |html: &str| {
            let html = crate::resolver::html::fragment(html).unwrap();
            post_body(html.select(&scraper::Selector::parse("blockquote > p").unwrap()))
        };
        assert_eq!(
            body("<blockquote><p>a  b<br>c<br><br><br>see pic.x.com/1 here</p><p>second <a href=\"https://t.co/2\">pic.twitter.com/2</a> <a href=\"https://t.co/3\">pic.x.com/3</a></p></blockquote>"),
            "a b\nc\n\nsee pic.x.com/1 here\n\nsecond"
        );
        assert_eq!(
            body("<blockquote><p>caption <a>pic.twitter.com/2</a></p></blockquote>"),
            "caption"
        );
        let v = serde_json::json!({
            "url": "https://x.com/jack/status/20",
            "author_name": "jack",
            "author_url": "https://x.com/jack",
            "html": "<blockquote><p><a href=\"https://t.co/1\">pic.twitter.com/1</a></p>&mdash; jack</blockquote>",
        });
        let base = ResourceMeta::new("https://x.com/jack/status/20", "x", 3600);
        let doc = post_card(base, "20", &v).unwrap();
        crate::sources::kit::checked_doc(&X, &doc);
        assert_eq!(doc.name.as_deref(), Some("Post by jack"));
        assert_eq!(doc.description, None);
    }

    /// The token is react-tweet's, as JavaScript writes the number in base 36 (vectors from
    /// Node's `((Number(id) / 1e15) * Math.PI).toString(36)`).
    #[test]
    fn tokens_as_javascript_writes_them() {
        for (id, written, token_) in [
            ("1", "0.000000000bhi2ay3f28n", "bhi2ay3f28n"),
            ("2", "0.000000000mz04lw6u4h9", "mz4lw6u4h9"),
            ("7", "0.0000000028eig4mnxfp", "28eig4mnxfp"),
            ("20", "0.000000006dq1a2xwd93", "6dq1a2xwd93"),
            ("1000", "0.00000008v25s032yek", "8v25s32yek"),
            ("123456789", "0.0000ng9m4sqe3h", "ng9m4sqe3h"),
            ("999999999999999999", "2f9.lc2ug9mm", "2f9lc2ug9mm"),
            ("1234567890123456789", "2zq.ic77uqyk", "2zqic77uqyk"),
            ("1585341984679469056", "3uc.hycv2wqc", "3uchycv2wqc"),
            ("1882872996031066248", "4kb.7x30g2zj", "4kb7x3g2zj"),
            ("2039473910987534599", "4xz.72cimlmx", "4xz72cimlmx"),
            ("2119830751713829276", "54z.n7jw1lqj", "54zn7jw1lqj"),
        ] {
            let value = id.parse::<f64>().unwrap() / 1e15 * std::f64::consts::PI;
            assert_eq!(radix36(value), written, "{id}");
            assert_eq!(token(id), token_, "{id}");
        }
        assert_eq!(radix36(0.0), "0");
        assert_eq!(radix36(35.0), "z");
        assert_eq!(radix36(36.5), "10.i");
        assert!(syndication_url("20").contains("&token=6dq1a2xwd93&"));
    }

    /// The card of a recorded syndication answer (`syndication-{id}.json`).
    fn syndicated_doc(file: &str) -> ResourceMeta {
        let id = file
            .strip_prefix("syndication-")
            .and_then(|f| f.strip_suffix(".json"))
            .unwrap();
        let v: Value = serde_json::from_slice(&read(file)).unwrap();
        let base = ResourceMeta::new(&format!("https://x.com/i/web/status/{id}"), "x", 3600);
        let doc = syndicated_card(base, id, &v).unwrap();
        crate::sources::kit::checked_doc(&X, &doc);
        doc
    }

    /// A text post: its author with their mark and avatar, its time and counts, and the fields
    /// older clients read.
    #[test]
    fn a_post_from_the_syndication_endpoint() {
        let doc = syndicated_doc("syndication-20.json");
        assert_eq!(doc.name.as_deref(), Some("just setting up my twttr"));
        assert_eq!(doc.attributes["author"], "jack");
        assert_eq!(doc.attributes["published"], "2006-03-21");
        assert_eq!(doc.image, None);
        assert_eq!(
            doc.source_root.as_deref(),
            Some("https://x.com/jack/status/20")
        );
        let post = doc.post.unwrap();
        assert_eq!(post.network, "x");
        assert_eq!(post.url, "https://x.com/jack/status/20");
        assert_eq!(post.text, "just setting up my twttr");
        assert_eq!(post.author.handle.as_deref(), Some("jack"));
        assert_eq!(post.author.verified, Some(true));
        assert_eq!(post.author.verified_type.as_deref(), Some("blue"));
        assert!(post
            .author
            .avatar
            .unwrap()
            .starts_with("https://pbs.twimg.com/"));
        assert_eq!(
            post.published.unwrap().to_rfc3339(),
            "2006-03-21T20:50:14+00:00"
        );
        let counts = post.counts.unwrap();
        assert!(counts.likes.unwrap() > 300_000);
        assert!(post.media.is_empty() && post.quoted.is_none());
        assert_eq!(post.language.as_deref(), Some("en"));
        // An answer for another post is no card of this one.
        let v: Value = serde_json::from_slice(&read("syndication-20.json")).unwrap();
        let base = ResourceMeta::new("https://x.com/jack/status/21", "x", 3600);
        assert!(syndicated_card(base, "21", &v).is_err());
    }

    /// A photo at X's medium size, its link (`pic.x.com`) left out of the text; the photo is the
    /// card's `image` too.
    #[test]
    fn a_post_with_a_photo() {
        let doc = syndicated_doc("syndication-2119830751713829276.json");
        let post = doc.post.as_ref().unwrap();
        assert!(post.text.ends_with("concludes with the exact same thing"));
        assert!(!post.text.contains("t.co") && post.entities.is_empty());
        assert_eq!(post.media.len(), 1);
        let photo = &post.media[0];
        assert_eq!(photo.kind, MediaKind::Photo);
        assert_eq!(
            photo.url,
            "https://pbs.twimg.com/media/HWsmi3PXkAABeHx?format=png&name=medium"
        );
        assert_eq!((photo.width, photo.height), (Some(531), Some(414)));
        assert_eq!(doc.image.as_deref(), Some(photo.url.as_str()));
        assert_eq!(post.author.avatar_shape.as_deref(), Some("circle"));
        assert_eq!(post.counts.as_ref().unwrap().replies, Some(22));
        assert_eq!(
            doc.description.as_deref().unwrap(),
            "this guy has been on a rampage trying to dunk on me for saying bitcoin is dying in el \
             salvador\n\nwhen his own viral post from just 3 months ago concludes with the exact \
             same thing"
        );
    }

    /// A video plays its best MP4 of at most 720p, its still the poster; a mention links its
    /// account (UTF-16 offsets); a government account's mark and square avatar.
    #[test]
    fn a_post_with_a_video() {
        let post = syndicated_doc("syndication-2039473910987534599.json")
            .post
            .unwrap();
        let video = &post.media[0];
        assert_eq!(video.kind, MediaKind::Video);
        assert!(video.url.contains("amplify_video_thumb"));
        assert_eq!(video.poster.as_deref(), Some(video.url.as_str()));
        assert_eq!(
            video.video_url.as_deref(),
            Some("https://video.twimg.com/amplify_video/2039472704156577792/vid/avc1/1280x720/ZV4C5POdZKCcdt5h.mp4")
        );
        assert_eq!(video.video_type.as_deref(), Some("video/mp4"));
        let mention = &post.entities[0];
        assert_eq!(mention.kind, EntityKind::Mention);
        assert_eq!(mention.href, "https://x.com/NASAKennedy");
        let utf16: Vec<u16> = post.text.encode_utf16().collect();
        assert_eq!(
            String::from_utf16(&utf16[mention.start as usize..mention.end as usize]).unwrap(),
            "@NASAKennedy"
        );
        assert_eq!(post.author.verified_type.as_deref(), Some("government"));
        assert_eq!(post.author.avatar_shape.as_deref(), Some("square"));
        assert!(post.text.ends_with("astronauts on Mars."));
        // The best MP4 of at most 720p, else the smallest; one of no size (a GIF's) plays.
        let variants = serde_json::json!([
            {"content_type": "video/mp4", "bitrate": 9, "url": "https://v.example.com/vid/1920x1080/a.mp4"},
            {"content_type": "application/x-mpegURL", "url": "https://v.example.com/pl/a.m3u8"},
            {"content_type": "video/mp4", "bitrate": 5, "url": "https://v.example.com/vid/1080x1920/b.mp4"},
        ]);
        assert_eq!(
            best_mp4(&variants).as_deref(),
            Some("https://v.example.com/vid/1080x1920/b.mp4")
        );
        let variants = serde_json::json!([
            {"content_type": "video/mp4", "bitrate": 2, "url": "https://v.example.com/vid/720x1280/c.mp4"},
            {"content_type": "video/mp4", "bitrate": 1, "url": "https://v.example.com/vid/480x852/d.mp4"},
            {"content_type": "video/mp4", "bitrate": 3, "url": "http://v.example.com/vid/480x852/e.mp4"},
        ]);
        assert_eq!(
            best_mp4(&variants).as_deref(),
            Some("https://v.example.com/vid/720x1280/c.mp4")
        );
    }

    /// X's text escapes `&`, `<` and `>`, and its indices count the escaped text: the slices are
    /// taken there and unescaped. A reply's leading mentions (before `display_text_range`) are
    /// not shown.
    #[test]
    fn indices_count_the_escaped_text() {
        let post = syndicated_doc("syndication-1650975586469261312.json")
            .post
            .unwrap();
        assert!(post.text.contains("See what AT&T engineer, Suja John"));
        assert!(post.text.ends_with("#ConnectingChangesEverything"));
        let utf16: Vec<u16> = post.text.encode_utf16().collect();
        let shown: Vec<(EntityKind, String)> = post
            .entities
            .iter()
            .map(|e| {
                (
                    e.kind,
                    String::from_utf16(&utf16[e.start as usize..e.end as usize]).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (EntityKind::Mention, "@AST_SpaceMobile".to_owned()),
                (
                    EntityKind::Hashtag,
                    "#ConnectingChangesEverything".to_owned()
                ),
            ]
        );
        assert_eq!(
            post.entities[1].href,
            "https://x.com/hashtag/ConnectingChangesEverything"
        );
        let reply = serde_json::json!({
            "text": "@jack a &lt;b&gt; &amp; #c 😀 $X https://t.co/1",
            "display_text_range": [6, 46],
            "entities": {
                "user_mentions": [{"indices": [0, 5], "screen_name": "jack"}],
                "hashtags": [{"indices": [24, 26], "text": "c"}],
                "symbols": [{"indices": [29, 31], "text": "X"}],
                "urls": [{"indices": [32, 46], "url": "https://t.co/1",
                          "display_url": "example.com/a…", "expanded_url": "https://example.com/a/b"}]
            }
        });
        let (text, entities) = post_text(&reply);
        assert_eq!(text, "a <b> & #c 😀 $X example.com/a…");
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let shown: Vec<String> = entities
            .iter()
            .map(|e| String::from_utf16(&utf16[e.start as usize..e.end as usize]).unwrap())
            .collect();
        assert_eq!(shown, ["#c", "$X", "example.com/a…"]);
        assert_eq!(entities[1].href, "https://x.com/search?q=%24X");
    }

    #[test]
    fn a_post_with_a_gif() {
        let post = syndicated_doc("syndication-1882872996031066248.json")
            .post
            .unwrap();
        let gif = &post.media[0];
        assert_eq!(gif.kind, MediaKind::Gif);
        assert_eq!(
            gif.video_url.as_deref(),
            Some("https://video.twimg.com/tweet_video/GiFPAi8WYAEgiBu.mp4")
        );
        assert_eq!(gif.alt.as_deref(), Some("Earth Blue Ghost GIF by NASA"));
    }

    /// Three photos, links shown as X shows them and linked where they go, and the quoted post
    /// with its own photo and no quoted post of its own.
    #[test]
    fn a_post_quoting_another() {
        let post = syndicated_doc("syndication-2040939165572108545.json")
            .post
            .unwrap();
        assert_eq!(post.media.len(), 3);
        assert!(post.media.iter().all(|m| m.kind == MediaKind::Photo));
        let utf16: Vec<u16> = post.text.encode_utf16().collect();
        let shown = |e: &post::Entity| {
            String::from_utf16(&utf16[e.start as usize..e.end as usize]).unwrap()
        };
        let links: Vec<(String, &str)> = post
            .entities
            .iter()
            .map(|e| (shown(e), e.href.as_str()))
            .collect();
        assert_eq!(
            links[0],
            (
                "plus.nasa.gov/scheduled-vide…".to_owned(),
                "https://plus.nasa.gov/scheduled-video/nasas-artemis-ii-crew-flies-around-the-moon-official-broadcast/"
            )
        );
        assert_eq!(links.len(), 4);
        assert!(!post.text.contains("t.co/"));
        // Its bounds keep a link X shortened with `…` at the end of a text.
        let kept = post.clone().bounded().unwrap();
        assert_eq!(kept.quoted.as_ref().unwrap().entities.len(), 1);
        assert_eq!(kept.entities, post.entities);
        let quoted = post.quoted.unwrap();
        assert_eq!(
            quoted.url,
            "https://x.com/spacesfuture/status/2040936255358464306"
        );
        assert_eq!(quoted.text, "x.com/SpacesFuture/s…");
        assert_eq!(quoted.media.len(), 1);
        assert!(quoted.quoted.is_none());
        assert_eq!(post.author.verified, Some(false));
    }

    /// The oEmbed endpoint answers when the syndication endpoint gives no post (here none, or a
    /// tombstone): text, author and the time the ID carries.
    #[tokio::test(start_paused = true)]
    async fn oembed_answers_when_the_syndication_endpoint_gives_no_post() {
        let id = "2119830751713829276";
        let mut oembed = url::Url::parse(OEMBED).unwrap();
        oembed
            .query_pairs_mut()
            .append_pair("url", &format!("https://x.com/joenakamoto/status/{id}"));
        let syndication = syndication_url(id);
        for answer in [
            None,
            Some(br#"{"__typename":"TweetTombstone"}"#.to_vec()),
            Some(b"{}".to_vec()),
            Some(br#"{"__typename":"Tweet","id_str":"20"}"#.to_vec()),
            Some(b"<html>".to_vec()),
        ] {
            let mut routes = vec![(
                oembed.as_str(),
                200,
                "application/json",
                read("oembed-joenakamoto-2119830751713829276.json"),
            )];
            if let Some(body) = answer.clone() {
                routes.push((syndication.as_str(), 200, "application/json", body));
            }
            let (egress, recorded) = crate::sources::fixture::egress(routes);
            let cx = Context {
                egress: &egress,
                ttl: 3600,
            };
            let doc = X
                .resolve(&cx, &format!("https://x.com/joenakamoto/status/{id}"))
                .await
                .unwrap();
            crate::sources::kit::checked_doc(&X, &doc);
            assert_eq!(recorded.asked()[0], syndication);
            let post = doc.post.unwrap();
            assert!(post.text.starts_with("this guy has been on a rampage"));
            assert_eq!(post.author.handle.as_deref(), Some("joenakamoto"));
            assert!(post.media.is_empty() && post.counts.is_none());
            assert_eq!(
                post.published.unwrap().to_rfc3339(),
                "2026-11-09T16:33:30.416+00:00"
            );
        }
        // The syndication endpoint's post is the card, and no oEmbed is asked.
        let (egress, recorded) = crate::sources::fixture::egress(vec![(
            syndication.as_str(),
            200,
            "application/json",
            read("syndication-2119830751713829276.json"),
        )]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let doc = X
            .resolve(
                &cx,
                &format!("https://twitter.com/JoeNakamoto/status/{id}/photo/1"),
            )
            .await
            .unwrap();
        assert_eq!(recorded.asked(), std::slice::from_ref(&syndication));
        assert_eq!(doc.post.unwrap().media.len(), 1);
        assert_eq!(
            doc.source_root.as_deref(),
            Some("https://x.com/joenakamoto/status/2119830751713829276")
        );
        // A rate limit waits: the stored card stays.
        let (egress, _) = crate::sources::fixture::egress(vec![(
            syndication.as_str(),
            429,
            "application/json",
            b"{}".to_vec(),
        )]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let error = X
            .resolve(&cx, &format!("https://x.com/joenakamoto/status/{id}"))
            .await
            .unwrap_err();
        assert!(error.is::<crate::resolver::RetryLater>());
        assert_eq!(id_time("20"), None);
    }

    /// A transport whose read of X's syndication host fails: its TLS handshake (`true`), or its
    /// answer's content type, refused as the real read refuses it (`false`). Every other host
    /// answers as recorded.
    struct SyndicationFails(std::sync::Arc<crate::sources::fixture::Recorded>, bool);
    #[async_trait::async_trait]
    impl crate::resolver::egress::Transport for SyndicationFails {
        async fn get(
            &self,
            url: &url::Url,
            addresses: &[std::net::SocketAddr],
        ) -> Result<crate::resolver::egress::Fetched> {
            self.get_with(url, addresses, &Default::default()).await
        }
        async fn get_with(
            &self,
            url: &url::Url,
            addresses: &[std::net::SocketAddr],
            options: &FetchOptions,
        ) -> Result<crate::resolver::egress::Fetched> {
            if url.host_str() == Some("cdn.syndication.twimg.com") {
                return Err(if self.1 {
                    anyhow::anyhow!("invalid peer certificate: UnknownIssuer")
                } else {
                    anyhow::Error::new(crate::resolver::ErrorClass("policy"))
                        .context("content type is not allowed")
                });
            }
            crate::resolver::egress::Transport::get_with(&*self.0, url, addresses, options).await
        }
    }

    /// A read of the syndication endpoint that got no answer about the post (its host's name did
    /// not resolve, its answer passed the size cap, its TLS handshake failed) fails, so the
    /// stored card stays and oEmbed's poorer card never replaces it. An answer that names no post
    /// (one whose content type the fetch refuses, a 404) still gives oEmbed's card.
    #[tokio::test(start_paused = true)]
    async fn a_syndication_read_without_an_answer_fails_the_read() {
        let id = "2119830751713829276";
        let link = format!("https://x.com/joenakamoto/status/{id}");
        let mut oembed = url::Url::parse(OEMBED).unwrap();
        oembed.query_pairs_mut().append_pair("url", &link);
        let syndication = syndication_url(id);
        let answered = read("oembed-joenakamoto-2119830751713829276.json");
        // The syndication host's name does not resolve.
        let (egress, recorded) = crate::sources::fixture::egress_without_name(
            "cdn.syndication.twimg.com",
            vec![(oembed.as_str(), 200, "application/json", answered.clone())],
        );
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let error = X.resolve(&cx, &link).await.unwrap_err();
        assert_eq!(crate::resolver::error_class(&error), "dns", "{error:#}");
        assert!(recorded.asked().is_empty(), "{:?}", recorded.asked());
        // Its answer is past the size cap.
        let (egress, recorded) = crate::sources::fixture::egress(vec![
            (oembed.as_str(), 200, "application/json", answered.clone()),
            (syndication.as_str(), 200, "!too-large", vec![]),
        ]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let error = X.resolve(&cx, &link).await.unwrap_err();
        assert_eq!(
            crate::resolver::error_class(&error),
            "too_large",
            "{error:#}"
        );
        assert_eq!(recorded.asked(), std::slice::from_ref(&syndication));
        // Its TLS handshake fails (no answer X gave): the read fails, oEmbed is not asked.
        // An answer whose content type the fetch refuses names no post: oEmbed's card.
        for tls in [true, false] {
            let (_, recorded) = crate::sources::fixture::egress(vec![(
                oembed.as_str(),
                200,
                "application/json",
                answered.clone(),
            )]);
            let egress = crate::resolver::egress::Egress::with_backends(
                Default::default(),
                std::sync::Arc::new(crate::sources::fixture::PublicDns),
                std::sync::Arc::new(SyndicationFails(recorded.clone(), tls)),
            );
            let cx = Context {
                egress: &egress,
                ttl: 3600,
            };
            let read = X.resolve(&cx, &link).await;
            if tls {
                let error = read.unwrap_err();
                assert_eq!(crate::resolver::error_class(&error), "parse", "{error:#}");
                assert!(recorded.asked().is_empty(), "{:?}", recorded.asked());
            } else {
                read.unwrap();
                assert_eq!(recorded.asked(), [oembed.to_string()]);
            }
        }
        // It answers that there is no such post: oEmbed's card.
        let (egress, recorded) = crate::sources::fixture::egress(vec![
            (oembed.as_str(), 200, "application/json", answered),
            (
                syndication.as_str(),
                404,
                "application/json",
                b"{}".to_vec(),
            ),
        ]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let doc = X.resolve(&cx, &link).await.unwrap();
        assert_eq!(recorded.asked(), [syndication, oembed.to_string()]);
        assert!(doc
            .post
            .unwrap()
            .text
            .starts_with("this guy has been on a rampage"));
    }

    #[test]
    fn a_profile_from_its_page() {
        let fetched = crate::sources::fixture::page(
            "https://x.com/X",
            "text/html",
            read("profile-x.html.gz"),
            None,
        );
        let page = crate::resolver::web::extract("https://x.com/X", &fetched, 3600)
            .unwrap()
            .doc;
        let base = ResourceMeta::new("https://x.com/X", "x", 3600);
        let doc = profile_card(base.clone(), "x", &page);
        crate::sources::kit::checked_doc(&X, &doc);
        assert_eq!(doc.type_name, "Person");
        assert_eq!(doc.name.as_deref(), Some("X"));
        assert_eq!(doc.description.as_deref(), Some("what's happening?!"));
        assert!(doc
            .image
            .as_deref()
            .unwrap()
            .starts_with("https://pbs.twimg.com/"));
        assert_eq!(doc.attributes["handle"], "x");
        // A page naming another handle (a redirect to someone else) gives the plain card.
        let doc = profile_card(base, "jack", &page);
        crate::sources::kit::checked_doc(&X, &doc);
        assert_eq!(doc.name.as_deref(), Some("Profile on x.com"));
        assert_eq!(doc.description, None);
    }

    #[test]
    fn syndication_url_matches_embed_widget_vectors() {
        let expected_url = |id: &str, token_val: &str, extra: &[(&str, &str)]| {
            let mut url = url::Url::parse(SYNDICATION).unwrap();
            {
                let mut pairs = url.query_pairs_mut();
                pairs
                    .append_pair("id", id)
                    .append_pair("lang", "en")
                    .append_pair("features", FEATURES)
                    .append_pair("token", token_val);
                for (k, v) in extra {
                    pairs.append_pair(k, v);
                }
            }
            String::from(url)
        };
        type VectorCase = (
            &'static str,
            &'static str,
            &'static [(&'static str, &'static str)],
        );
        let cases: &[VectorCase] = &[
            (
                "20",
                "6dq1a2xwd93",
                &[
                    ("ze8mfk", "k88uky2gg23"),
                    ("j1ghe1", "l489jzjbkh2l"),
                    ("pyx60j", "68a70akmheav"),
                    ("cs3zr6", "p84s16ahxl7f"),
                    ("fakayn", "21k8d1xsh8oz"),
                    ("04bfdv", "268jflo5t1gs"),
                    ("vntql1", "2f8yq440qrk8"),
                ],
            ),
            (
                "1882872996031066248",
                "4kb7x3g2zj",
                &[
                    ("fhsdyv", "4vgu498r42nv"),
                    ("87h1uo", "2rx1pw8pdybe"),
                    ("jlowz9", "6t81lbgccuhr"),
                    ("jvd4dw", "b15my8nbk95n"),
                    ("7movh2", "3b928nf62zzy"),
                    ("43wvka", "9az8kaw8y7d4"),
                    ("2ke1sq", "180o86ikkogqn"),
                ],
            ),
            (
                "2119830751713829276",
                "54zn7jw1lqj",
                &[
                    ("kipc7l", "vca98fx3kb7b"),
                    ("7nes8z", "1mvg48euyhwd"),
                    ("oj23ak", "1qx836fvj57p"),
                    ("247t0g", "gr98tvp58pdq"),
                    ("7e740e", "3trmez8qze4q"),
                    ("9c4bc8", "6nntr8dxav9"),
                    ("yatt3s", "3853i5ab8p5f"),
                ],
            ),
            (
                "1650975586469261312",
                "42oxu1sy9q",
                &[
                    ("oeyw7u", "g2qa48lbgujb"),
                    ("1kpncv", "j838yyumulcs"),
                    ("hv5j5f", "12ljx8fu8rdpg"),
                    ("74yfn0", "3583i5ab8p5f"),
                    ("fhkog8", "16s4om98t8de"),
                    ("6tq75n", "2z7vkx80ypkg"),
                ],
            ),
            (
                "9999999999999999999",
                "o8nxcsgioad",
                &[
                    ("iondgk", "0"),
                    ("k19h3b", "d870bf040j8e"),
                    ("k6wzg5", "0"),
                    ("y85ice", "0"),
                    ("k7f84w", "0"),
                    ("r5uch9", "1h8pypwsqmqw"),
                ],
            ),
        ];
        for (id, tok, extra) in cases {
            let got_extra: Vec<(String, String)> = extra_params(id);
            let want_extra: Vec<(String, String)> = extra
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            assert_eq!(got_extra, want_extra, "{id}");
            assert_eq!(
                syndication_url(id),
                expected_url(id, tok, extra),
                "syndication_url({id})"
            );
        }
        assert_eq!(js_number_string(0.0), "0");
        assert_eq!(js_number_string(1e-6), "0.000001");
        assert_eq!(js_number_string(1e-7), "1e-7");
        assert_eq!(js_number_string(1e20), "100000000000000000000");
        assert_eq!(js_number_string(1.23e21), "1.23e+21");
    }

    struct SeenRequest {
        url: String,
        headers: Vec<(&'static str, String)>,
        user_agent: Option<String>,
    }

    struct CaptureSyndication {
        status: u16,
        body: Vec<u8>,
        content_type: &'static str,
        oembed_body: Vec<u8>,
        seen: std::sync::Mutex<Vec<SeenRequest>>,
    }

    #[async_trait::async_trait]
    impl crate::resolver::egress::Transport for CaptureSyndication {
        async fn get(
            &self,
            url: &url::Url,
            addresses: &[std::net::SocketAddr],
        ) -> Result<crate::resolver::egress::Fetched> {
            self.get_with(url, addresses, &Default::default()).await
        }
        async fn get_with(
            &self,
            url: &url::Url,
            _: &[std::net::SocketAddr],
            options: &FetchOptions,
        ) -> Result<crate::resolver::egress::Fetched> {
            self.seen.lock().unwrap().push(SeenRequest {
                url: url.to_string(),
                headers: options.headers.clone(),
                user_agent: options.user_agent.clone(),
            });
            if url.host_str() == Some("cdn.syndication.twimg.com") {
                return Ok(crate::resolver::egress::Fetched::answer(
                    url.clone(),
                    self.status,
                    self.content_type.into(),
                    self.body.clone(),
                ));
            }
            if url.host_str() == Some("publish.x.com") {
                return Ok(crate::resolver::egress::Fetched::answer(
                    url.clone(),
                    200,
                    "application/json".into(),
                    self.oembed_body.clone(),
                ));
            }
            Ok(crate::resolver::egress::Fetched::answer(
                url.clone(),
                404,
                "text/html".into(),
                vec![],
            ))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn syndicated_sends_origin_and_referer_and_falls_back_on_403_404() {
        let id = "20";
        let link = "https://x.com/jack/status/20";
        let expected_headers = vec![
            ("Origin", EMBED_ORIGIN.to_owned()),
            ("Referer", EMBED_REFERER.to_owned()),
        ];

        // 200 restores full syndication post (avatar, verified, counts).
        let transport = std::sync::Arc::new(CaptureSyndication {
            status: 200,
            body: read("syndication-20.json"),
            content_type: "application/json",
            oembed_body: read("oembed-jack-20.json"),
            seen: Default::default(),
        });
        let egress = crate::resolver::egress::Egress::with_backends(
            Default::default(),
            std::sync::Arc::new(crate::sources::fixture::PublicDns),
            transport.clone(),
        );
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let doc = X.resolve(&cx, link).await.unwrap();
        assert!(doc.post.as_ref().unwrap().author.avatar.is_some());
        let seen = std::mem::take(&mut *transport.seen.lock().unwrap());
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].url, syndication_url(id));
        assert_eq!(seen[0].headers, expected_headers);
        assert!(seen[0].user_agent.is_some());

        // 403 JSON, 403 HTML wall, and 404 still send Origin + Referer and fall back to oEmbed.
        for (status, ct, body) in [
            (
                403,
                "application/json",
                br#"{"error":"Forbidden."}"#.to_vec(),
            ),
            (
                403,
                "text/html",
                b"<html><title>Just a moment</title></html>".to_vec(),
            ),
            (404, "application/json", b"{}".to_vec()),
        ] {
            let transport = std::sync::Arc::new(CaptureSyndication {
                status,
                body,
                content_type: ct,
                oembed_body: read("oembed-jack-20.json"),
                seen: Default::default(),
            });
            let egress = crate::resolver::egress::Egress::with_backends(
                Default::default(),
                std::sync::Arc::new(crate::sources::fixture::PublicDns),
                transport.clone(),
            );
            let cx = Context {
                egress: &egress,
                ttl: 3600,
            };
            let doc = X.resolve(&cx, link).await.unwrap();
            let post = doc.post.unwrap();
            assert_eq!(post.text, "just setting up my twttr");
            assert_eq!(post.author.avatar, None);
            let seen = std::mem::take(&mut *transport.seen.lock().unwrap());
            assert_eq!(seen.len(), 2, "status={status} ct={ct}");
            assert_eq!(seen[0].url, syndication_url(id));
            assert_eq!(seen[0].headers, expected_headers);
            assert!(seen[1].url.starts_with(OEMBED));
            assert!(seen[1].headers.is_empty());
        }
    }
}
