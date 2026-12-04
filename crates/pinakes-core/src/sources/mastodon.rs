//! Mastodon posts, read from the instance's own API (`/api/v1/statuses/{id}`) on any instance.
//! A post is keyed on its ActivityPub id: every address of it on its own server becomes one
//! resource; a copy seen through another server keeps its own card. No key; Mastodon allows 300
//! requests per 5 minutes per address. A server whose answer is not JSON is remembered as not
//! Mastodon, and its links get ordinary web cards. A JSON refusal (a private post, a server that
//! refuses unauthenticated reads) gives that link a web card and marks nothing.
use super::{text, web_url, Context, Declined, Example, HostMemo, Source};
use crate::{
    model::ResourceMeta,
    post::{self, Author, Counts, EntityKind, Media, MediaKind, Post},
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::LazyLock;

pub struct Mastodon;

/// Which hosts answered as Mastodon, and which did not.
static INSTANCES: LazyLock<HostMemo> = LazyLock::new(HostMemo::default);

fn status_id(value: &str) -> Option<&str> {
    (!value.is_empty() && value.len() <= 20 && value.bytes().all(|b| b.is_ascii_digit()))
        .then_some(value)
}
fn account(value: &str) -> bool {
    let name = value.split('@').next().unwrap_or_default();
    !name.is_empty()
        && value.len() <= 300
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-@".contains(&b))
}

/// A post on an instance: `https://{host}/@{account}/{id}`, or `/users/{account}/statuses/{id}`
/// (the form of a post's ActivityPub id, so the account is one of the server's own).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    /// The account the link names: `name`, or `name@server`.
    pub account: String,
    pub id: String,
}

impl Target {
    pub fn of_uri(uri: &str) -> Option<Self> {
        let url = super::kit::web_url(uri)?;
        if url.scheme() != "https" || url.port().is_some() {
            return None;
        }
        let segments: Vec<&str> = url.path_segments()?.collect();
        let (user, id) = match segments.as_slice() {
            [user, id] => (user.strip_prefix('@')?, status_id(id)?),
            ["users", user, "statuses", id] if !user.contains('@') => (*user, status_id(id)?),
            _ => return None,
        };
        account(user).then_some(Self {
            host: url.host_str()?.to_ascii_lowercase(),
            account: user.to_owned(),
            id: id.to_owned(),
        })
    }
    /// Whether `acct` (a status's `account.acct`: `name` for an account of the server,
    /// `name@server` for another server's) is the account the link names, whatever the case. A
    /// link may name an account of its own server with the server (`name@{host}`).
    fn names(&self, acct: &str) -> bool {
        self.account.eq_ignore_ascii_case(acct)
            || self.account.split_once('@').is_some_and(|(name, server)| {
                !acct.contains('@')
                    && name.eq_ignore_ascii_case(acct)
                    && server.eq_ignore_ascii_case(&self.host)
            })
    }
}

/// HTML post content as plain text, its line breaks and paragraphs kept (`social::html_lines`).
fn plain(html: &str) -> String {
    match crate::resolver::html::fragment(html) {
        Ok(fragment) => super::lines(&super::social::html_lines(fragment.root_element())),
        Err(_) => String::new(),
    }
}

/// HTML post content as its text ([`plain`]) and its links, mentions and hashtags, each where
/// the text shows it: a link classed `hashtag` is a hashtag, one classed `mention` a mention.
fn rich(html: &str) -> (String, Vec<post::Entity>) {
    let Ok(fragment) = crate::resolver::html::fragment(html) else {
        return (String::new(), vec![]);
    };
    let body = super::lines(&super::social::html_lines(fragment.root_element()));
    let anchor = scraper::Selector::parse("a[href]").expect("static selector");
    let links = fragment.select(&anchor).filter_map(|a| {
        let href = a.value().attr("href")?.trim().to_owned();
        web_url(&href)?;
        let classes: Vec<&str> = a.value().classes().collect();
        let kind = if classes.contains(&"hashtag") {
            EntityKind::Hashtag
        } else if classes.contains(&"mention") {
            EntityKind::Mention
        } else {
            EntityKind::Url
        };
        let shown = a.text().collect::<String>();
        let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        Some((shown, kind, href))
    });
    let entities = post::find_in(&body, links);
    (body, entities)
}

/// A status's photos and videos (`media_attachments`): an image's preview, a video's or GIF's
/// still with the MP4 itself (`url`) to play. Audio and unknown attachments are left out.
fn attachments(v: &Value) -> Vec<Media> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let still = text(&m["preview_url"]).or_else(|| text(&m["url"]))?;
            let dimension = |key: &str| {
                m["meta"]["original"][key]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
            };
            let size = (dimension("width"), dimension("height"));
            let alt = text(&m["description"]);
            let video = text(&m["url"]);
            match m["type"].as_str()? {
                "image" => Some(Media::photo(still, size.0, size.1, alt)),
                "video" => Some(Media::video(
                    MediaKind::Video,
                    still,
                    video,
                    "video/mp4",
                    size,
                    alt,
                )),
                "gifv" => Some(Media::video(
                    MediaKind::Gif,
                    still,
                    video,
                    "video/mp4",
                    size,
                    alt,
                )),
                _ => None,
            }
        })
        .collect()
}

/// A status as its post: its author (the handle with its server), text with its links, media,
/// counts and content warning. `host` is the server that answered, whose own accounts' `acct`
/// names no server.
fn status_post(v: &Value, host: &str) -> Option<Post> {
    let account = &v["account"];
    let acct = text(&account["acct"])?;
    let handle = if acct.contains('@') {
        acct.clone()
    } else {
        format!("{acct}@{host}")
    };
    let (body, entities) = rich(&text(&v["content"]).unwrap_or_default());
    let url = text(&v["url"])
        .filter(|u| web_url(u).is_some())
        .or_else(|| text(&v["uri"]))?;
    Some(Post {
        network: "mastodon".into(),
        url,
        author: Author {
            name: text(&account["display_name"]).or(Some(acct)),
            handle: Some(handle),
            avatar: text(&account["avatar_static"]).or_else(|| text(&account["avatar"])),
            verified: None,
            url: text(&account["url"]),
            ..Author::default()
        },
        text: body,
        entities,
        published: post::time(&v["created_at"]),
        media: attachments(&v["media_attachments"]),
        quoted: None,
        counts: Counts::now(
            v["favourites_count"].as_u64(),
            v["replies_count"].as_u64(),
            v["reblogs_count"].as_u64(),
        ),
        language: text(&v["language"]),
        content_warning: text(&v["spoiler_text"]),
        sensitive: v["sensitive"] == true,
    })
}

/// The card of a status, or `None` when the instance says it does not exist. A body that is not
/// a Mastodon status, or a status of another account than the link's, is `Declined`.
pub fn card(
    mut doc: ResourceMeta,
    target: &Target,
    status: u16,
    body: &[u8],
) -> Result<Option<ResourceMeta>> {
    let v: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return Err(Declined.into()),
    };
    match status {
        200 => {}
        404 | 410 if v["error"].is_string() => return Ok(None),
        401 | 403 | 404 | 405 => return Err(Declined.into()),
        s => anyhow::bail!("the instance answered {s}"),
    }
    let (Some(id), Some(ap)) = (text(&v["id"]), text(&v["uri"])) else {
        return Err(Declined.into());
    };
    anyhow::ensure!(id == target.id, "the instance answered for another post");
    let account = &v["account"];
    // The post's id under another account's name is not an address of the post.
    if !text(&account["acct"]).is_some_and(|acct| target.names(&acct)) {
        return Err(Declined.into());
    }
    let ap = web_url(&ap).context("no ActivityPub id")?;
    let mut post = status_post(&v, &target.host);
    // The post's text is the content's ([`rich`] reads what [`plain`] does): it is read once.
    let content = match &post {
        Some(post) => post.text.clone(),
        None => text(&v["content"]).map(|c| plain(&c)).unwrap_or_default(),
    };
    let warning = text(&v["spoiler_text"]);
    doc.set_type("SocialMediaPosting");
    let by = text(&account["display_name"]).or_else(|| text(&account["acct"]));
    // A content warning stands in for the text it hides.
    let shown = warning.clone().unwrap_or(content);
    doc.name = if shown.is_empty() {
        by.as_ref().map(|by| format!("Post by {by}"))
    } else {
        Some(super::excerpt(&shown, 120))
    };
    doc.description = (!shown.is_empty()).then(|| super::excerpt_lines(&shown, 200));
    // The post it quotes, where its author accepted the quote (Mastodon 4.4's `quote`).
    if let Some(post) = post.as_mut() {
        let quote = &v["quote"];
        post.quoted = (quote["state"] == "accepted")
            .then(|| status_post(&quote["quoted_status"], &target.host))
            .flatten()
            .map(Box::new);
    }
    // Its first photo or video still, none when they are sensitive; the author's avatar only
    // for a post without media.
    doc.image = match v["media_attachments"][0]["preview_url"].as_str() {
        Some(_) if v["sensitive"] == true => None,
        Some(preview) => Some(preview),
        None => account["avatar_static"].as_str(),
    }
    .and_then(web_url)
    .map(String::from);
    doc.post = post;
    for (key, value) in [
        ("author", text(&account["acct"])),
        ("author_name", text(&account["display_name"])),
        ("published", text(&v["created_at"])),
        (
            "replies",
            v["replies_count"].as_u64().map(|n| n.to_string()),
        ),
        (
            "reblogs",
            v["reblogs_count"].as_u64().map(|n| n.to_string()),
        ),
        (
            "favourites",
            v["favourites_count"].as_u64().map(|n| n.to_string()),
        ),
        ("content_warning", warning),
        // An author who has not opted in to search (the `opted_out` fact): the card stays a
        // link preview, as Mastodon shows one, but its text is never searchable nor kept in the
        // change history.
        ("opted_out", not_opted_in(account).then(|| "true".into())),
        ("activitypub_id", Some(ap.to_string())),
        (
            "page_url",
            text(&v["url"]).filter(|u| web_url(u).is_some_and(|u| same_host(&u, &target.host))),
        ),
    ] {
        if let Some(value) = value {
            doc.attributes.insert(key.into(), value);
        }
    }
    // Every address of the post on its own server becomes an alias of its ActivityPub id. A
    // server answering with another host's id (a copy, or a claim) keeps its own card: only the
    // id's own server could say that the two are one post.
    if same_host(&ap, &target.host) {
        doc.source_root = Some(ap.to_string());
    }
    Ok(Some(doc))
}

/// Whether an account has not opted in to search: it has not opted in to full-text search of its
/// public posts (`indexable: false`, Mastodon's default), or it asked search engines not to index
/// its profile (`noindex`, which the profile's `robots` meta tag also carries). Either keeps its
/// posts out of search.
fn not_opted_in(account: &Value) -> bool {
    account["indexable"] == false || account["noindex"] == true
}

/// Whether `url` is on the link's server: the same host, the default HTTPS port and no user
/// part.
fn same_host(url: &url::Url, host: &str) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .host_str()
            .is_some_and(|h| h.trim_end_matches('.').eq_ignore_ascii_case(host))
}

#[async_trait]
impl Source for Mastodon {
    fn name(&self) -> &'static str {
        "mastodon"
    }
    fn e2e(&self) -> Option<super::E2e> {
        use super::{E2e, E2eAnswer, E2eSample};
        Some(E2e {
            samples: &[E2eSample {
                kind: "mastodon",
                uri: "https://mastodon.social/@Gargron/1",
                card_type: "SocialMediaPosting",
                group_with: None,
            }],
            answers: &[E2eAnswer {
                host: "mastodon.social",
                path: "/api/v1/statuses/1",
                query: &[],
                header: None,
                content_type: "application/json",
                file: "status-1.json",
            }],
        })
    }
    fn reads(&self, uri: &str) -> bool {
        Target::of_uri(uri).is_some_and(|t| INSTANCES.get(&t.host) != Some(false))
    }
    fn facts(&self) -> &'static [&'static str] {
        &[
            "author",
            "author_name",
            "published",
            "replies",
            "reblogs",
            "favourites",
            "content_warning",
            "activitypub_id",
            "page_url",
            "opted_out",
        ]
    }
    fn social(&self, doc: &ResourceMeta) -> bool {
        doc.type_name == "SocialMediaPosting"
    }
    fn examples(&self) -> &'static [Example] {
        &[Example {
            uri: "https://mastodon.social/@Gargron/1",
            card_type: "SocialMediaPosting",
        }]
    }
    async fn resolve(&self, cx: &Context<'_>, uri: &str) -> Result<ResourceMeta> {
        let target = Target::of_uri(uri).context("not a Mastodon post")?;
        let known = INSTANCES.get(&target.host);
        if known == Some(false) {
            return Err(Declined.into());
        }
        let f = cx
            .fetch(
                &format!("https://{}/api/v1/statuses/{}", target.host, target.id),
                // A missing post's 404 says so in JSON, which tells Mastodon from another site.
                &super::json_with_errors(),
            )
            .await?;
        let (doc, read, status, body) =
            (cx.card(uri, self), target.clone(), f.status, f.body.clone());
        let result =
            crate::resolver::html::blocking(move || card(doc, &read, status, &body)).await?;
        // Only an answer that is not JSON at all says the server is not Mastodon; a JSON
        // refusal (a private post, one server's rule) is about this post alone.
        let json = serde_json::from_slice::<Value>(&f.body).is_ok();
        match &result {
            Err(e) if e.is::<Declined>() && !json => INSTANCES.set(&target.host, false),
            Ok(Some(_)) => INSTANCES.set(&target.host, true),
            _ => {}
        }
        match result? {
            Some(doc) => Ok(doc),
            // "Not found" in JSON is Mastodon's word for a post that is gone only from a server
            // that has answered as Mastodon; any other program may answer a path so.
            None if known == Some(true) => Ok(cx.missing(uri, self)),
            None => Err(Declined.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(file: &str) -> Vec<u8> {
        crate::sources::fixture::read("mastodon", file)
    }
    fn link(uri: &str) -> Target {
        Target::of_uri(uri).unwrap_or_else(|| panic!("{uri}"))
    }

    #[test]
    fn addresses() {
        for (uri, host, id) in [
            ("https://mastodon.social/@Gargron/1", "mastodon.social", "1"),
            (
                "https://mastodon.social/users/Gargron/statuses/1",
                "mastodon.social",
                "1",
            ),
            (
                "https://fosstodon.org/@someone@mastodon.social/113000000000000000",
                "fosstodon.org",
                "113000000000000000",
            ),
        ] {
            let target = link(uri);
            assert_eq!(
                (target.host.as_str(), target.id.as_str()),
                (host, id),
                "{uri}"
            );
        }
        for uri in [
            "https://mastodon.social/@Gargron",
            "https://medium.com/@someone/a-title-1a2b3c",
            "https://www.tiktok.com/@someone/video/123",
            "https://mastodon.social/@Gargron/1/reblogs",
            "http://mastodon.social/@Gargron/1",
        ] {
            assert_eq!(Target::of_uri(uri), None, "{uri}");
        }
    }

    /// A hostile status's text reads in linear time: thousands of links after a long text, whose
    /// text the post does not show (each searched for in vain) or does (each counted from the
    /// start), and a long run of spaces followed by thousands of empty paragraphs, also in a
    /// quoted status. Each card takes a fraction of a second of CPU time; the quadratic reads
    /// took minutes.
    #[test]
    fn a_hostile_status_text_reads_in_linear_time() {
        let target = link("https://mastodon.social/@Gargron/1");
        let base = ResourceMeta::new("https://mastodon.social/@Gargron/1", "mastodon", 3600);
        let status: Value = serde_json::from_slice(&read("status-1.json")).unwrap();
        let long = "word ".repeat(50_000);
        let misses = format!(
            "<p>{long}</p>{}",
            "<a href=\"https://example.org/\"><style>q</style></a>".repeat(8_000)
        );
        let hits = format!(
            "<p>{long}{}</p>",
            "<a href=\"https://example.org/\">x</a> ".repeat(8_000)
        );
        let blanks = format!("<p>{}</p>{}", " ".repeat(200_000), "<p></p>".repeat(20_000));
        for (content, quoted) in [
            (misses.as_str(), None),
            (hits.as_str(), None),
            (blanks.as_str(), None),
            ("<p>plain</p>", Some(blanks.as_str())),
        ] {
            let mut v = status.clone();
            v["content"] = content.into();
            if let Some(quoted) = quoted {
                let mut q = status.clone();
                q["content"] = quoted.into();
                v["quote"] = serde_json::json!({"state": "accepted", "quoted_status": q});
            }
            let body = serde_json::to_vec(&v).unwrap();
            let started = crate::capability::thread_cpu_time();
            let doc = card(base.clone(), &target, 200, &body).unwrap().unwrap();
            let used = crate::capability::thread_cpu_time() - started;
            assert!(used < std::time::Duration::from_secs(5), "{used:?}");
            let post = doc.post.unwrap();
            assert_eq!(post.quoted.is_some(), quoted.is_some());
            if content != blanks {
                assert!(post.text.starts_with("word word") || post.text == "plain");
            }
        }
    }

    #[test]
    fn statuses() {
        let target = link("https://mastodon.social/@Gargron/1");
        let base = ResourceMeta::new("https://mastodon.social/@Gargron/1", "mastodon", 3600);
        let doc = card(base.clone(), &target, 200, &read("status-1.json"))
            .unwrap()
            .unwrap();
        crate::sources::kit::checked_doc(&Mastodon, &doc);
        assert_eq!(doc.type_name, "SocialMediaPosting");
        assert_eq!(doc.attributes["author"], "Gargron");
        assert_eq!(
            doc.attributes["activitypub_id"],
            "https://mastodon.social/users/Gargron/statuses/1"
        );
        assert_eq!(
            doc.source_root.as_deref(),
            Some("https://mastodon.social/users/Gargron/statuses/1")
        );
        assert!(doc.image.is_some());
        let media = link("https://mastodon.social/@Mastodon/116929144390213579");
        let doc = card(
            base.clone(),
            &media,
            200,
            &read("status-media-116929144390213579.json"),
        )
        .unwrap()
        .unwrap();
        assert!(doc.image.as_deref().unwrap().starts_with("https://"));
        // Its paragraphs stay apart in the description; the name is one line.
        assert!(doc
            .description
            .as_deref()
            .unwrap()
            .starts_with("New in Mastodon 4.6: Newsletters 📬\n\nMastodon servers now support"));
        assert!(doc
            .name
            .as_deref()
            .unwrap()
            .starts_with("New in Mastodon 4.6: Newsletters 📬 Mastodon servers now support"));
        assert!(
            card(base.clone(), &target, 404, &read("status-missing.json"))
                .unwrap()
                .is_none()
        );
        // Another server's 404 page is not Mastodon's: the link goes to the web fetch.
        let error = card(base.clone(), &target, 404, &read("not-mastodon.html")).unwrap_err();
        assert!(error.is::<Declined>());
        assert!(card(base, &media, 200, &read("status-1.json")).is_err());
    }

    /// The post from the API it reads: author with avatar and server, text with its links and
    /// mentions (UTF-16 offsets), photo, counts; a video plays its MP4, a quote is the quoted
    /// post, and sensitive media is no `image`.
    #[test]
    fn the_post_as_mastodon_shows_it() {
        let target = link("https://mastodon.social/@Mastodon/116929144390213579");
        let base = ResourceMeta::new(
            "https://mastodon.social/@Mastodon/116929144390213579",
            "mastodon",
            3600,
        );
        let body = read("status-media-116929144390213579.json");
        let doc = card(base.clone(), &target, 200, &body).unwrap().unwrap();
        let post = doc.post.as_ref().unwrap();
        assert_eq!(post.network, "mastodon");
        assert_eq!(
            post.url,
            "https://mastodon.social/@Mastodon/116929144390213579"
        );
        assert_eq!(
            post.author.handle.as_deref(),
            Some("Mastodon@mastodon.social")
        );
        assert!(post
            .author
            .avatar
            .as_deref()
            .unwrap()
            .starts_with("https://"));
        assert_eq!(post.author.verified, None);
        assert!(post
            .text
            .starts_with("New in Mastodon 4.6: Newsletters 📬\n\nMastodon servers now support"));
        assert_eq!(post.media.len(), 1);
        assert_eq!(post.media[0].kind, MediaKind::Photo);
        assert_eq!(doc.image.as_deref(), Some(post.media[0].url.as_str()));
        assert!(post.counts.as_ref().unwrap().likes.is_some());
        assert!(post.published.is_some());
        let utf16: Vec<u16> = post.text.encode_utf16().collect();
        let blog = post
            .entities
            .iter()
            .find(|e| e.kind == EntityKind::Url)
            .unwrap();
        assert_eq!(
            String::from_utf16(&utf16[blog.start as usize..blog.end as usize]).unwrap(),
            "https://blog.joinmastodon.org/2026/06/mastodon-4.6/"
        );
        for e in &post.entities {
            let shown = String::from_utf16(&utf16[e.start as usize..e.end as usize]).unwrap();
            match e.kind {
                EntityKind::Hashtag => assert!(shown.starts_with('#'), "{shown}"),
                EntityKind::Mention => assert!(shown.starts_with('@'), "{shown}"),
                EntityKind::Url => assert!(e.href.starts_with("https://"), "{shown}"),
            }
        }
        // A video, sensitive, quoting a post whose author accepted the quote.
        let mut v: Value = serde_json::from_slice(&body).unwrap();
        v["media_attachments"][0]["type"] = "video".into();
        v["media_attachments"][0]["url"] = "https://files.mastodon.social/v.mp4".into();
        v["sensitive"] = true.into();
        v["spoiler_text"] = "spoilers".into();
        let mut quoted: Value = serde_json::from_slice(&read("status-1.json")).unwrap();
        quoted["account"]["acct"] = "Gargron".into();
        v["quote"] = serde_json::json!({"state": "accepted", "quoted_status": quoted});
        let doc = card(base.clone(), &target, 200, &serde_json::to_vec(&v).unwrap())
            .unwrap()
            .unwrap();
        let post = doc.post.unwrap();
        assert_eq!(post.media[0].kind, MediaKind::Video);
        assert_eq!(
            post.media[0].video_url.as_deref(),
            Some("https://files.mastodon.social/v.mp4")
        );
        assert!(post.sensitive);
        assert_eq!(post.content_warning.as_deref(), Some("spoilers"));
        assert_eq!(doc.image, None);
        let quoted = post.quoted.unwrap();
        assert_eq!(
            quoted.author.handle.as_deref(),
            Some("Gargron@mastodon.social")
        );
        // A quote its author has not accepted shows nothing of the quoted post.
        v["quote"]["state"] = "pending".into();
        let doc = card(base, &target, 200, &serde_json::to_vec(&v).unwrap())
            .unwrap()
            .unwrap();
        assert!(doc.post.unwrap().quoted.is_none());
        // A post without media shows its author's avatar as `image`.
        let doc = card(
            ResourceMeta::new("https://mastodon.social/@Gargron/1", "mastodon", 3600),
            &link("https://mastodon.social/@Gargron/1"),
            200,
            &read("status-1.json"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(doc.image, doc.post.unwrap().author.avatar);
    }

    #[test]
    fn an_author_not_opted_in_to_search_keeps_a_card_marked_opted_out() {
        let target = link("https://mastodon.social/@Gargron/1");
        let base = ResourceMeta::new("https://mastodon.social/@Gargron/1", "mastodon", 3600);
        let doc = card(base.clone(), &target, 200, &read("status-1-opted-out.json"))
            .unwrap()
            .unwrap();
        crate::sources::kit::checked_doc(&Mastodon, &doc);
        // A link preview, as Mastodon shows one; search and history read the mark.
        assert_eq!(doc.name.as_deref(), Some("Hello world"));
        assert!(doc.image.is_some());
        assert_eq!(doc.attributes["opted_out"], "true");
        assert_eq!(
            doc.source_root.as_deref(),
            Some("https://mastodon.social/users/Gargron/statuses/1")
        );
        let doc = card(base, &target, 200, &read("status-1.json"))
            .unwrap()
            .unwrap();
        assert!(!doc.attributes.contains_key("opted_out"));
    }

    #[test]
    fn a_post_under_another_accounts_name_is_not_the_links() {
        let base = ResourceMeta::new("https://mastodon.social/@Gargron/1", "mastodon", 3600);
        let post = read("status-1.json");
        // Post 1 is Gargron's: its id under any other account is no address of it.
        for uri in [
            "https://mastodon.social/@anyone/1",
            "https://mastodon.social/users/anyone/statuses/1",
            "https://mastodon.social/@Gargron@example.org/1",
            "https://mastodon.social/@Gargron.x/1",
        ] {
            let error = card(base.clone(), &link(uri), 200, &post).unwrap_err();
            assert!(error.is::<Declined>(), "{uri}: {error}");
        }
        // The account in another case, or named with its server, is the same account.
        for uri in [
            "https://mastodon.social/@gargron/1",
            "https://mastodon.social/users/GARGRON/statuses/1",
            "https://mastodon.social/@Gargron@Mastodon.Social/1",
        ] {
            let doc = card(base.clone(), &link(uri), 200, &post).unwrap().unwrap();
            assert_eq!(doc.attributes["author"], "Gargron", "{uri}");
        }
        // A copy on another server names the account with its server.
        let mut copy: Value = serde_json::from_slice(&post).unwrap();
        copy["account"]["acct"] = "Gargron@mastodon.social".into();
        let copy = serde_json::to_vec(&copy).unwrap();
        let seen = link("https://fosstodon.org/@gargron@mastodon.social/1");
        let doc = card(base.clone(), &seen, 200, &copy).unwrap().unwrap();
        assert_eq!(doc.source_root, None);
        for uri in [
            "https://fosstodon.org/@Gargron/1",
            "https://fosstodon.org/@Gargron@fosstodon.org/1",
        ] {
            let error = card(base.clone(), &link(uri), 200, &copy).unwrap_err();
            assert!(error.is::<Declined>(), "{uri}: {error}");
        }
        // A status that names no account is not Mastodon's.
        let mut nameless: Value = serde_json::from_slice(&post).unwrap();
        nameless["account"]["acct"] = Value::Null;
        let nameless = serde_json::to_vec(&nameless).unwrap();
        let ours = link("https://mastodon.social/@Gargron/1");
        let error = card(base, &ours, 200, &nameless).unwrap_err();
        assert!(error.is::<Declined>());
        // The ActivityPub form names an account of the server itself.
        assert_eq!(
            Target::of_uri("https://mastodon.social/users/Gargron@mastodon.social/statuses/1"),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_server_that_answered_as_mastodon_says_a_post_is_gone() {
        const JSON: &str = "application/json";
        let host = "gone.mastodon.example";
        let api = |id: u64| format!("https://{host}/api/v1/statuses/{id}");
        let uri = |id: u64| format!("https://{host}/@Gargron/{id}");
        let (egress, _) = crate::sources::fixture::egress(vec![
            (&api(1), 200, JSON, read("status-1.json")),
            (&api(2), 404, JSON, read("status-missing.json")),
            (&api(3), 410, JSON, br#"{"error":"Gone"}"#.to_vec()),
        ]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        // A JSON 404 or 410 with an `error` from a host never seen as Mastodon may be any
        // program's: the link goes to the web fetch, and the host stays unmarked.
        for id in [2, 3] {
            let error = Mastodon.resolve(&cx, &uri(id)).await.unwrap_err();
            assert!(error.is::<Declined>(), "{id}: {error}");
            assert!(Mastodon.reads(&uri(id)), "{id}");
        }
        // Once the host has answered with a post, its "not found" is Mastodon's.
        let doc = Mastodon.resolve(&cx, &uri(1)).await.unwrap();
        assert_eq!(doc.type_name, "SocialMediaPosting");
        for id in [2, 3] {
            let doc = Mastodon.resolve(&cx, &uri(id)).await.unwrap();
            assert_eq!(doc.status, crate::model::Status::Missing, "{id}");
        }
    }

    #[test]
    fn a_user_part_or_port_is_another_server() {
        for id in [
            "https://someone@mastodon.social/users/Gargron/statuses/1",
            "https://mastodon.social:8443/users/Gargron/statuses/1",
            "http://mastodon.social/users/Gargron/statuses/1",
        ] {
            let url = url::Url::parse(id).unwrap();
            assert!(!same_host(&url, "mastodon.social"), "{id}");
        }
        let url = url::Url::parse("https://Mastodon.Social./users/a/statuses/1").unwrap();
        assert!(same_host(&url, "mastodon.social"));
    }

    #[test]
    fn another_hosts_id_roots_nothing() {
        // A server answering with another host's ActivityPub id (here someone else's post, as a
        // hostile server could) keeps its own card: no alias of that post, no page elsewhere.
        let evil = link("https://evil.example/@Gargron/1");
        let base = ResourceMeta::new("https://evil.example/@Gargron/1", "mastodon", 3600);
        let doc = card(base.clone(), &evil, 200, &read("status-1.json"))
            .unwrap()
            .unwrap();
        assert_eq!(doc.source_root, None);
        assert!(!doc.attributes.contains_key("page_url"));
        let mut hostile: Value = serde_json::from_slice(&read("status-1.json")).unwrap();
        hostile["uri"] = "https://www.paypal.com/signin".into();
        let ours = link("https://mastodon.social/@Gargron/1");
        let doc = card(base, &ours, 200, &serde_json::to_vec(&hostile).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(doc.source_root, None);
    }
}
