//! Bluesky posts and profiles, read from the public AppView (`public.api.bsky.app`). No key. A
//! post's identity is its at-URI: every address of it, by handle or by DID, becomes one resource
//! named by the DID.
use super::{excerpt, excerpt_lines, text, web_url, Context, Example, Source};
use crate::{
    model::ResourceMeta,
    post::{self, Author, Counts, EntityKind, Media, MediaKind, Post},
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use serde_json::Value;

pub struct Bluesky;

const APPVIEW: &str = "https://public.api.bsky.app/xrpc";

/// A DID (`did:plc:…`, `did:web:…`).
fn did(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("did:") else {
        return false;
    };
    let Some((method, id)) = rest.split_once(':') else {
        return false;
    };
    matches!(method, "plc" | "web")
        && !id.is_empty()
        && value.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:%".contains(&b))
}
/// A handle: a domain name.
fn handle(value: &str) -> bool {
    value.len() <= 253
        && value.contains('.')
        && value.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}
/// A record key: letters, digits and `.-_:~`, but not `.` or `..`, which a web address reads as
/// steps of its path.
fn rkey(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value.len() <= 512
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:~".contains(&b))
}

/// What a Bluesky link names: an actor (a DID or a handle) and, for a post, its record key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub actor: String,
    pub post: Option<String>,
}

impl Target {
    /// `https://bsky.app/profile/{actor}[/post/{rkey}]` or `at://{actor}[/app.bsky.feed.post/{rkey}]`.
    pub fn of_uri(uri: &str) -> Option<Self> {
        let (actor, rest): (&str, Vec<&str>) = if let Some(at) = uri.strip_prefix("at://") {
            let mut parts = at.split('/');
            let actor = parts.next()?;
            (actor, parts.collect())
        } else {
            let url = super::kit::web_url(uri)?;
            if !matches!(url.host_str()?, "bsky.app" | "www.bsky.app") {
                return None;
            }
            let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
            let ["profile", actor, rest @ ..] = segments.as_slice() else {
                return None;
            };
            let rest = match rest {
                [] => vec![],
                ["post", key] => vec!["app.bsky.feed.post", key],
                _ => return None,
            };
            let actor = percent_encoding::percent_decode_str(actor)
                .decode_utf8()
                .ok()?;
            return Self::new(&actor, &rest);
        };
        Self::new(actor, &rest)
    }
    fn new(actor: &str, rest: &[&str]) -> Option<Self> {
        let actor = actor.to_ascii_lowercase();
        if !(did(&actor) || handle(&actor)) {
            return None;
        }
        let post = match rest {
            [] => None,
            ["app.bsky.feed.post", key] if rkey(key) => Some((*key).to_owned()),
            _ => return None,
        };
        Some(Self { actor, post })
    }
    fn by_did(&self) -> bool {
        did(&self.actor)
    }
    /// The address by DID: the root of every spelling.
    pub fn root_with(&self, did: &str) -> String {
        match &self.post {
            Some(key) => format!("https://bsky.app/profile/{did}/post/{key}"),
            None => format!("https://bsky.app/profile/{did}"),
        }
    }
}

/// The DID a `resolveHandle` answer names.
pub fn resolved_did(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    v["did"].as_str().filter(|d| did(d)).map(str::to_owned)
}

/// Whether a `resolveHandle` error (400) says the handle names no account, as Bluesky words it
/// (`InvalidRequest`, "Unable to resolve handle") or as a plain `NotFound`.
pub fn unknown_handle(body: &[u8]) -> bool {
    matches!(
        error_name(body).as_deref(),
        Some("InvalidRequest" | "NotFound" | "HandleNotFound")
    )
}

/// Whether an account carries the `!no-unauthenticated` self-label.
fn no_unauthenticated(labels: &Value) -> bool {
    labels
        .as_array()
        .is_some_and(|l| l.iter().any(|l| l["val"] == "!no-unauthenticated"))
}

/// What an error answer (400) names in `error`, when it is JSON.
fn error_name(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    v["error"].as_str().map(str::to_owned)
}

/// An account as a post shows it, from Bluesky's view of it: its name, handle, avatar and
/// verification (`verified` from its `verification`, a trusted verifier's mark as `verifier`).
fn post_author(a: &Value) -> Author {
    let handle = text(&a["handle"]).filter(|h| handle(h) && h != "handle.invalid");
    let verification = &a["verification"];
    let verifier = verification["trustedVerifierStatus"] == "valid";
    Author {
        name: text(&a["displayName"]).or_else(|| handle.clone()),
        url: handle
            .clone()
            .or_else(|| text(&a["did"]).filter(|d| did(d)))
            .map(|actor| format!("https://bsky.app/profile/{actor}")),
        handle,
        avatar: text(&a["avatar"]).filter(|u| web_url(u).is_some()),
        verified: verification
            .is_object()
            .then(|| verification["verifiedStatus"] == "valid" || verifier),
        verified_type: verifier.then(|| "verifier".into()),
        avatar_shape: None,
    }
}

/// A post's web address from its at-URI (by DID).
fn page_of(at_uri: &str) -> Option<String> {
    let (actor, rest) = at_uri.strip_prefix("at://")?.split_once('/')?;
    let key = rest.strip_prefix("app.bsky.feed.post/")?;
    (did(actor) && rkey(key)).then(|| format!("https://bsky.app/profile/{actor}/post/{key}"))
}

/// A post record's text and its facets (links, mentions, tags; UTF-8 byte spans) as entities.
fn rich(record: &Value) -> (String, Vec<post::Entity>) {
    let body = record["text"].as_str().unwrap_or_default().to_owned();
    let spans = record["facets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let start = f["index"]["byteStart"].as_u64()? as usize;
            let end = f["index"]["byteEnd"].as_u64()? as usize;
            let feature = &f["features"][0];
            let (kind, href) = match feature["$type"].as_str()? {
                "app.bsky.richtext.facet#link" => (EntityKind::Url, text(&feature["uri"])?),
                "app.bsky.richtext.facet#mention" => (
                    EntityKind::Mention,
                    text(&feature["did"])
                        .filter(|d| did(d))
                        .map(|d| format!("https://bsky.app/profile/{d}"))?,
                ),
                "app.bsky.richtext.facet#tag" => {
                    let tag = text(&feature["tag"])?;
                    let mut url = url::Url::parse("https://bsky.app/hashtag/").ok()?;
                    url.path_segments_mut().ok()?.pop().push(&tag);
                    (EntityKind::Hashtag, url.to_string())
                }
                _ => return None,
            };
            Some((start, end, kind, href))
        });
    let entities = post::from_bytes(&body, spans);
    (body, entities)
}

/// The photos and video of an embed's view: `images#view`, `gallery#view`, `video#view` (an
/// HLS playlist; a GIF when its presentation says so), or the media of `recordWithMedia#view`.
fn embed_media(e: &Value) -> Vec<Media> {
    let size = |v: &Value| {
        let side = |key: &str| {
            v["aspectRatio"][key]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
        };
        (side("width"), side("height"))
    };
    let photo = |v: &Value, thumb: &str| {
        let url = text(&v[thumb]).or_else(|| text(&v["fullsize"]))?;
        let (width, height) = size(v);
        Some(Media::photo(url, width, height, text(&v["alt"])))
    };
    let video = |v: &Value| {
        let kind = if v["presentation"] == "gif" {
            MediaKind::Gif
        } else {
            MediaKind::Video
        };
        Some(Media::video(
            kind,
            text(&v["thumbnail"])?,
            text(&v["playlist"]),
            "application/x-mpegURL",
            size(v),
            text(&v["alt"]),
        ))
    };
    let all = |list: &Value, thumb: &str| -> Vec<Media> {
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| match v["$type"].as_str() {
                Some(t) if t.ends_with("#viewVideo") => video(v),
                _ => photo(v, thumb),
            })
            .collect()
    };
    match e["$type"].as_str() {
        Some("app.bsky.embed.images#view") => all(&e["images"], "thumb"),
        Some("app.bsky.embed.gallery#view") => all(&e["items"], "thumbnail"),
        Some("app.bsky.embed.video#view") => video(e).into_iter().collect(),
        Some("app.bsky.embed.recordWithMedia#view") => embed_media(&e["media"]),
        _ => vec![],
    }
}

/// Whether a post's labels mark its media sensitive (adult or graphic content).
fn sensitive(labels: &Value) -> bool {
    labels.as_array().is_some_and(|l| {
        l.iter().any(|l| {
            matches!(
                l["val"].as_str(),
                Some("porn" | "sexual" | "nudity" | "graphic-media" | "gore")
            )
        })
    })
}

/// The post an embed's view quotes (`record#view`, or the record of `recordWithMedia#view`),
/// when it is a post Bluesky shows: none for a post gone, blocked or detached, a feed or a list,
/// or one whose author asked apps not to show it to logged-out viewers.
fn quoted(e: &Value) -> Option<Post> {
    let record = match e["$type"].as_str()? {
        "app.bsky.embed.record#view" => &e["record"],
        "app.bsky.embed.recordWithMedia#view" => &e["record"]["record"],
        _ => return None,
    };
    let value = &record["value"];
    if record["$type"] != "app.bsky.embed.record#viewRecord"
        || value["$type"] != "app.bsky.feed.post"
        || no_unauthenticated(&record["author"]["labels"])
    {
        return None;
    }
    let (body, entities) = rich(value);
    Some(Post {
        network: "bluesky".into(),
        url: page_of(record["uri"].as_str()?)?,
        author: post_author(&record["author"]),
        text: body,
        entities,
        published: post::time(&value["createdAt"]).or_else(|| post::time(&record["indexedAt"])),
        media: record["embeds"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(embed_media)
            .collect(),
        quoted: None,
        counts: Counts::now(
            record["likeCount"].as_u64(),
            record["replyCount"].as_u64(),
            record["repostCount"].as_u64(),
        ),
        language: text(&value["langs"][0]),
        content_warning: None,
        sensitive: sensitive(&record["labels"]),
    })
}

/// The card of a post from `getPostThread`, or `None` when Bluesky says the post does not exist
/// (`NotFound`, or a `#notFoundPost` or `#blockedPost` thread). Any other answer it cannot read
/// is an error: the stored card stays.
pub fn post_card(
    mut doc: ResourceMeta,
    at_uri: &str,
    status: u16,
    body: &[u8],
) -> Result<Option<ResourceMeta>> {
    let v: Value = match status {
        200 => serde_json::from_slice(body).context("Bluesky answered no JSON")?,
        400 if error_name(body).as_deref() == Some("NotFound") => return Ok(None),
        s => anyhow::bail!("Bluesky answered {s}"),
    };
    let thread = &v["thread"];
    match thread["$type"].as_str() {
        Some("app.bsky.feed.defs#threadViewPost") => {}
        // A deleted or blocked post.
        Some("app.bsky.feed.defs#notFoundPost" | "app.bsky.feed.defs#blockedPost") => {
            return Ok(None)
        }
        _ => anyhow::bail!("Bluesky answered no post thread"),
    }
    let post = &thread["post"];
    anyhow::ensure!(post["uri"] == at_uri, "Bluesky answered for another post");
    let author = &post["author"];
    doc.set_type("SocialMediaPosting");
    doc.site = "bsky.app".into();
    // An author who asked apps not to show their content to logged-out viewers: the post
    // resolves and groups, but its card shows no text, image or name.
    if no_unauthenticated(&author["labels"]) {
        doc.name = Some("Post on bsky.app".into());
        doc.attributes.insert("at_uri".into(), at_uri.to_owned());
        doc.attributes.insert("opted_out".into(), "true".into());
        return Ok(Some(doc));
    }
    let body_text = text(&post["record"]["text"]).unwrap_or_default();
    let by = text(&author["displayName"]).or_else(|| text(&author["handle"]));
    doc.name = if body_text.is_empty() {
        by.as_ref().map(|by| format!("Post by {by}"))
    } else {
        Some(excerpt(&body_text, 120))
    };
    doc.description = (!body_text.is_empty()).then(|| excerpt_lines(&body_text, 200));
    let record = &post["record"];
    let (shown, entities) = rich(record);
    let the_post = Post {
        network: "bluesky".into(),
        url: page_of(at_uri).context("not a post's at-URI")?,
        author: post_author(author),
        text: shown,
        entities,
        published: post::time(&record["createdAt"]).or_else(|| post::time(&post["indexedAt"])),
        media: embed_media(&post["embed"]),
        quoted: quoted(&post["embed"]).map(Box::new),
        counts: Counts::now(
            post["likeCount"].as_u64(),
            post["replyCount"].as_u64(),
            post["repostCount"].as_u64(),
        ),
        language: text(&record["langs"][0]),
        content_warning: None,
        sensitive: sensitive(&post["labels"]),
    };
    // Its first photo or video still, none when they are sensitive; the author's avatar only
    // for a post without media.
    doc.image = match the_post.media.first() {
        Some(_) => the_post.first_image(),
        None => author["avatar"].as_str().map(str::to_owned),
    }
    .filter(|u| web_url(u).is_some());
    doc.post = Some(the_post);
    for (key, value) in [
        ("author", text(&author["handle"])),
        ("author_name", text(&author["displayName"])),
        ("published", text(&post["record"]["createdAt"])),
        ("likes", post["likeCount"].as_u64().map(|n| n.to_string())),
        (
            "reposts",
            post["repostCount"].as_u64().map(|n| n.to_string()),
        ),
        (
            "replies",
            post["replyCount"].as_u64().map(|n| n.to_string()),
        ),
        ("at_uri", Some(at_uri.to_owned())),
    ] {
        if let Some(value) = value {
            doc.attributes.insert(key.into(), value);
        }
    }
    Ok(Some(doc))
}

/// The card of a profile from `getProfile`, or `None` when there is no such actor.
pub fn profile_card(
    mut doc: ResourceMeta,
    did_: &str,
    status: u16,
    body: &[u8],
) -> Result<Option<ResourceMeta>> {
    let v: Value = match status {
        200 => serde_json::from_slice(body).context("Bluesky answered no JSON")?,
        400 if matches!(
            error_name(body).as_deref(),
            Some("InvalidRequest" | "NotFound" | "AccountTakedown")
        ) =>
        {
            return Ok(None)
        }
        s => anyhow::bail!("Bluesky answered {s}"),
    };
    anyhow::ensure!(v["did"] == did_, "Bluesky answered for another actor");
    doc.set_type("Person");
    doc.site = "bsky.app".into();
    if no_unauthenticated(&v["labels"]) {
        doc.name = Some("Profile on bsky.app".into());
        doc.attributes.insert("did".into(), did_.to_owned());
        doc.attributes.insert("opted_out".into(), "true".into());
        return Ok(Some(doc));
    }
    doc.name = text(&v["displayName"]).or_else(|| text(&v["handle"]));
    doc.description = text(&v["description"]).map(|d| excerpt(&d, 200));
    doc.image = text(&v["avatar"]).filter(|a| web_url(a).is_some());
    for (key, value) in [
        ("handle", text(&v["handle"])),
        ("did", Some(did_.to_owned())),
        (
            "followers",
            v["followersCount"].as_u64().map(|n| n.to_string()),
        ),
        ("posts", v["postsCount"].as_u64().map(|n| n.to_string())),
    ] {
        if let Some(value) = value {
            doc.attributes.insert(key.into(), value);
        }
    }
    Ok(Some(doc))
}

#[async_trait]
impl Source for Bluesky {
    fn name(&self) -> &'static str {
        "bluesky"
    }
    fn site(&self, _uri: &str) -> Option<&'static str> {
        Some("Bluesky")
    }
    fn e2e(&self) -> Option<super::E2e> {
        use super::{E2e, E2eAnswer, E2eSample};
        Some(E2e {
            samples: &[E2eSample {
                kind: "bluesky",
                uri: "https://bsky.app/profile/did:plc:z72i7hdynmk6r22z27h6tvur/post/3mxzez2m7wk2r",
                card_type: "SocialMediaPosting",
                group_with: None,
            }],
            answers: &[E2eAnswer {
                host: "public.api.bsky.app",
                path: "/xrpc/app.bsky.feed.getPostThread",
                query: &[],
                header: None,
                content_type: "application/json",
                file: "bsky-thread-3mxzez2m7wk2r.json",
            }],
        })
    }
    fn reads(&self, uri: &str) -> bool {
        Target::of_uri(uri).is_some()
    }
    /// Only spellings by DID are known from the link alone; a handle is resolved first.
    fn alias_root(&self, uri: &str) -> Option<String> {
        let target = Target::of_uri(uri)?;
        if !target.by_did() {
            return None;
        }
        let root = target.root_with(&target.actor);
        let (_, normalized, _) = crate::model::identity(uri).ok()?;
        (root != normalized).then_some(root)
    }
    fn facts(&self) -> &'static [&'static str] {
        &[
            "author",
            "author_name",
            "published",
            "likes",
            "reposts",
            "replies",
            "at_uri",
            "handle",
            "did",
            "followers",
            "posts",
            "opted_out",
        ]
    }
    fn social(&self, doc: &ResourceMeta) -> bool {
        // A post, and a profile (its bio is its author's own text).
        matches!(doc.type_name.as_str(), "SocialMediaPosting" | "Person")
    }
    fn examples(&self) -> &'static [Example] {
        &[
            Example {
                uri: "https://bsky.app/profile/bsky.app/post/3mxzez2m7wk2r",
                card_type: "SocialMediaPosting",
            },
            Example {
                uri: "https://bsky.app/profile/bsky.app",
                card_type: "Person",
            },
        ]
    }
    async fn resolve(&self, cx: &Context<'_>, uri: &str) -> Result<ResourceMeta> {
        let target = Target::of_uri(uri).context("not a Bluesky link")?;
        // Bluesky names what is wrong in an error's JSON (`NotFound`, an unknown handle).
        let json = super::json_with_errors();
        let did = if target.by_did() {
            target.actor.clone()
        } else {
            let f = cx
                .fetch(
                    &format!(
                        "{APPVIEW}/com.atproto.identity.resolveHandle?handle={}",
                        target.actor
                    ),
                    &json,
                )
                .await?;
            match f.status {
                200 => resolved_did(&f.body).context("no DID")?,
                400 if unknown_handle(&f.body) => return Ok(cx.missing(uri, self)),
                s => anyhow::bail!("Bluesky answered {s}"),
            }
        };
        let mut doc = match &target.post {
            Some(key) => {
                let at_uri = format!("at://{did}/app.bsky.feed.post/{key}");
                let mut url = url::Url::parse(&format!("{APPVIEW}/app.bsky.feed.getPostThread"))?;
                url.query_pairs_mut()
                    .append_pair("uri", &at_uri)
                    .append_pair("depth", "0")
                    .append_pair("parentHeight", "0");
                let f = cx.fetch(url.as_str(), &json).await?;
                post_card(cx.card(uri, self), &at_uri, f.status, &f.body)?
            }
            None => {
                let f = cx
                    .fetch(
                        &format!("{APPVIEW}/app.bsky.actor.getProfile?actor={did}"),
                        &json,
                    )
                    .await?;
                profile_card(cx.card(uri, self), &did, f.status, &f.body)?
            }
        }
        .unwrap_or_else(|| cx.missing(uri, self));
        // A link by handle becomes an alias of the address by DID.
        doc.source_root = Some(target.root_with(&did));
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Bluesky says in an error's JSON decides: a handle it cannot resolve and a post it
    /// calls `NotFound` are gone, any other 400 is an error. The read asks for the error's
    /// body, which the transport drops otherwise.
    #[tokio::test(start_paused = true)]
    async fn an_error_answer_is_read_for_what_it_says() {
        const JSON: &str = "application/json";
        let handle =
            |name: &str| format!("{APPVIEW}/com.atproto.identity.resolveHandle?handle={name}");
        let thread = format!(
            "{APPVIEW}/app.bsky.feed.getPostThread?uri=at%3A%2F%2F{}%2Fapp.bsky.feed.post%2F3aaaaaaaaaaaa&depth=0&parentHeight=0",
            DID.replace(':', "%3A")
        );
        let (egress, _) = crate::sources::fixture::egress(vec![
            (
                &handle("nobody.example.org"),
                400,
                JSON,
                br#"{"error":"InvalidRequest","message":"Unable to resolve handle"}"#.to_vec(),
            ),
            (
                &handle("limited.example.org"),
                400,
                JSON,
                br#"{"error":"SomethingElse","message":"x"}"#.to_vec(),
            ),
            (&thread, 400, JSON, read("bsky-thread-missing.json")),
        ]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let doc = Bluesky
            .resolve(&cx, "https://bsky.app/profile/nobody.example.org")
            .await
            .unwrap();
        assert_eq!(doc.status, crate::model::Status::Missing);
        assert!(Bluesky
            .resolve(&cx, "https://bsky.app/profile/limited.example.org")
            .await
            .is_err());
        let doc = Bluesky
            .resolve(
                &cx,
                &format!("https://bsky.app/profile/{DID}/post/3aaaaaaaaaaaa"),
            )
            .await
            .unwrap();
        assert_eq!(doc.status, crate::model::Status::Missing);
    }

    fn read(file: &str) -> Vec<u8> {
        crate::sources::fixture::read("bluesky", file)
    }
    const DID: &str = "did:plc:z72i7hdynmk6r22z27h6tvur";

    #[test]
    fn addresses() {
        let post = Target::of_uri("https://bsky.app/profile/bsky.app/post/3mxzez2m7wk2r").unwrap();
        assert_eq!(
            post,
            Target {
                actor: "bsky.app".into(),
                post: Some("3mxzez2m7wk2r".into())
            }
        );
        assert_eq!(
            Bluesky.alias_root("https://bsky.app/profile/bsky.app/post/3mxzez2m7wk2r"),
            None
        );
        let root = format!("https://bsky.app/profile/{DID}/post/3mxzez2m7wk2r");
        assert_eq!(post.root_with(DID), root);
        assert_eq!(
            Bluesky
                .alias_root(&format!("at://{DID}/app.bsky.feed.post/3mxzez2m7wk2r"))
                .as_deref(),
            Some(root.as_str())
        );
        assert_eq!(Bluesky.alias_root(&root), None);
        assert!(Bluesky.reads(&format!("https://bsky.app/profile/{DID}")));
        for uri in [
            "https://bsky.app/profile/bsky.app/lists/x",
            "https://bsky.app/search?q=x",
            "https://bsky.app/profile/not_a_handle",
            "at://bsky.app/app.bsky.feed.like/x",
        ] {
            assert!(!Bluesky.reads(uri), "{uri}");
        }
    }

    #[test]
    fn a_dot_is_not_a_record_key() {
        for key in [".", ".."] {
            let uri = format!("at://{DID}/app.bsky.feed.post/{key}");
            assert_eq!(Target::of_uri(&uri), None, "{uri}");
            assert!(!Bluesky.reads(&uri), "{uri}");
            assert_eq!(Bluesky.alias_root(&uri), None, "{uri}");
        }
        // A key that only holds dots among other characters is one.
        let uri = format!("at://{DID}/app.bsky.feed.post/a..b");
        assert!(Target::of_uri(&uri).is_some_and(|t| t.post.as_deref() == Some("a..b")));
    }

    #[test]
    fn an_author_who_opted_out_shows_nothing_of_theirs() {
        let at = format!("at://{DID}/app.bsky.feed.post/3mxzez2m7wk2r");
        let base = ResourceMeta::new(
            "https://bsky.app/profile/bsky.app/post/3mxzez2m7wk2r",
            "bluesky",
            3600,
        );
        let doc = post_card(
            base,
            &at,
            200,
            &read("bsky-thread-3mxzez2m7wk2r-no-unauthenticated.json"),
        )
        .unwrap()
        .unwrap();
        crate::sources::kit::checked_doc(&Bluesky, &doc);
        assert_eq!(doc.type_name, "SocialMediaPosting");
        assert_eq!(doc.name.as_deref(), Some("Post on bsky.app"));
        assert_eq!((doc.description, doc.image), (None, None));
        assert_eq!(doc.post, None);
        assert_eq!(
            doc.attributes.keys().collect::<Vec<_>>(),
            ["at_uri", "opted_out"]
        );
        let mut profile: Value =
            serde_json::from_slice(&read("bsky-profile-bsky-app.json")).unwrap();
        profile["labels"] = serde_json::json!([{"val": "!no-unauthenticated"}]);
        let base = ResourceMeta::new("https://bsky.app/profile/bsky.app", "bluesky", 3600);
        let doc = profile_card(base, DID, 200, &serde_json::to_vec(&profile).unwrap())
            .unwrap()
            .unwrap();
        crate::sources::kit::checked_doc(&Bluesky, &doc);
        assert_eq!(doc.name.as_deref(), Some("Profile on bsky.app"));
        assert_eq!((doc.description, doc.image), (None, None));
    }

    /// The card of a recorded thread answer (`bsky-thread-{key}.json`) of a post by `did_`.
    fn thread_post(did_: &str, file: &str) -> ResourceMeta {
        let key = file
            .strip_prefix("bsky-thread-")
            .and_then(|f| f.strip_suffix(".json"))
            .unwrap();
        let at = format!("at://{did_}/app.bsky.feed.post/{key}");
        let base = ResourceMeta::new(
            &format!("https://bsky.app/profile/{did_}/post/{key}"),
            "bluesky",
            3600,
        );
        let doc = post_card(base, &at, 200, &read(file)).unwrap().unwrap();
        crate::sources::kit::checked_doc(&Bluesky, &doc);
        doc
    }

    /// The post from the AppView it reads: the author with avatar and verification, the text with
    /// its facets (UTF-16 offsets), the quoted post, counts.
    #[test]
    fn the_post_as_bluesky_shows_it() {
        let doc = thread_post(DID, "bsky-thread-3mxzez2m7wk2r.json");
        let post = doc.post.as_ref().unwrap();
        assert_eq!(post.network, "bluesky");
        assert_eq!(
            post.url,
            format!("https://bsky.app/profile/{DID}/post/3mxzez2m7wk2r")
        );
        assert_eq!(post.author.handle.as_deref(), Some("bsky.app"));
        assert_eq!(post.author.verified, Some(true));
        assert_eq!(post.author.verified_type.as_deref(), Some("verifier"));
        assert_eq!(post.counts.as_ref().unwrap().likes, Some(1008));
        assert!(post.media.is_empty());
        // No media: the avatar stays the card's image.
        assert_eq!(doc.image, post.author.avatar);
        let quoted = post.quoted.as_ref().unwrap();
        assert_eq!(
            quoted.author.handle.as_deref(),
            Some("newsofprowrestling.bsky.social")
        );
        assert!(quoted
            .text
            .starts_with("\"The experience of a wrestling fan"));
        let utf16: Vec<u16> = quoted.text.encode_utf16().collect();
        let mention = &quoted.entities[0];
        assert_eq!(
            String::from_utf16(&utf16[mention.start as usize..mention.end as usize]).unwrap(),
            "@stholeary.bsky.social"
        );
        assert_eq!(quoted.counts.as_ref().unwrap().likes, Some(110));
        assert!(quoted.quoted.is_none());
    }

    /// An image with its alt text, a mention after a character UTF-16 counts as one; a video
    /// (an HLS playlist) shown as a GIF; a gallery of four.
    #[test]
    fn photos_and_videos() {
        let doc = thread_post(DID, "bsky-thread-3n2m24be4e223.json");
        let post = doc.post.unwrap();
        let image = &post.media[0];
        assert_eq!(image.kind, MediaKind::Photo);
        assert!(image.url.contains("/feed_thumbnail/"));
        assert_eq!(
            image.alt.as_deref(),
            Some("Graphic showing the Germ DM button at the top of a Bluesky profile.")
        );
        assert_eq!(doc.image.as_deref(), Some(image.url.as_str()));
        let utf16: Vec<u16> = post.text.encode_utf16().collect();
        let mention = post.entities.last().unwrap();
        assert_eq!(mention.kind, EntityKind::Mention);
        assert_eq!(
            String::from_utf16(&utf16[mention.start as usize..mention.end as usize]).unwrap(),
            "@germnetwork.com"
        );
        let post = thread_post(
            "did:plc:dalbbospvxinrzc7a5clbnyj",
            "bsky-thread-3n2xthjwiac22.json",
        )
        .post
        .unwrap();
        let video = &post.media[0];
        assert_eq!(video.kind, MediaKind::Gif);
        assert!(video
            .video_url
            .as_deref()
            .unwrap()
            .ends_with("/playlist.m3u8"));
        assert_eq!(video.video_type.as_deref(), Some("application/x-mpegURL"));
        assert!(video.poster.as_deref().unwrap().ends_with("/thumbnail.jpg"));
        assert_eq!((video.width, video.height), (Some(800), Some(1302)));
        let post = thread_post(
            "did:plc:fgxcknpm4lhmzizgyqq73bo6",
            "bsky-thread-3mz263w23ik2f.json",
        )
        .post
        .unwrap();
        // A gallery of five: the card keeps four, as many as a post's grid shows.
        assert_eq!(post.media.len(), 5);
        assert_eq!(post.clone().bounded().unwrap().media.len(), 4);
        assert_eq!(post.author.verified, Some(true));
        assert_eq!(post.author.verified_type, None);
        assert_eq!(post.text, "This one hurts. 💔\nRest well, Patrick. 🖖🏼");
        // Sensitive media is no image.
        let mut v: Value = serde_json::from_slice(&read("bsky-thread-3n2m24be4e223.json")).unwrap();
        v["thread"]["post"]["labels"] = serde_json::json!([{"val": "graphic-media"}]);
        let at = format!("at://{DID}/app.bsky.feed.post/3n2m24be4e223");
        let base = ResourceMeta::new(&at, "bluesky", 3600);
        let doc = post_card(base, &at, 200, &serde_json::to_vec(&v).unwrap())
            .unwrap()
            .unwrap();
        assert!(doc.post.unwrap().sensitive);
        assert_eq!(doc.image, None);
    }

    #[test]
    fn post_and_profile_cards() {
        assert_eq!(
            resolved_did(&read("bsky-resolve-bsky-app.json")).as_deref(),
            Some(DID)
        );
        let at = format!("at://{DID}/app.bsky.feed.post/3mxzez2m7wk2r");
        let base = ResourceMeta::new(
            "https://bsky.app/profile/bsky.app/post/3mxzez2m7wk2r",
            "bluesky",
            3600,
        );
        let doc = post_card(
            base.clone(),
            &at,
            200,
            &read("bsky-thread-3mxzez2m7wk2r.json"),
        )
        .unwrap()
        .unwrap();
        crate::sources::kit::checked_doc(&Bluesky, &doc);
        assert_eq!(doc.type_name, "SocialMediaPosting");
        assert!(doc
            .name
            .as_deref()
            .unwrap()
            .starts_with("“Pro wrestling conversations"));
        let a = &doc.attributes;
        assert_eq!(a["author"], "bsky.app");
        assert_eq!(a["likes"], "1008");
        assert_eq!(a["at_uri"], at);
        let missing = format!("at://{DID}/app.bsky.feed.post/3aaaaaaaaaaaa");
        assert!(post_card(
            base.clone(),
            &missing,
            400,
            &read("bsky-thread-missing.json")
        )
        .unwrap()
        .is_none());
        assert!(post_card(
            base.clone(),
            &missing,
            200,
            &read("bsky-thread-3mxzez2m7wk2r.json")
        )
        .is_err());

        // Bluesky's own word for a deleted or blocked post is "gone"; an answer that says
        // nothing readable (an empty or HTML body, another shape) is an error, so the stored
        // card stays.
        for gone in ["notFoundPost", "blockedPost"] {
            let body = format!(
                r#"{{"thread":{{"$type":"app.bsky.feed.defs#{gone}","uri":"{missing}"}}}}"#
            );
            assert!(post_card(base.clone(), &missing, 200, body.as_bytes())
                .unwrap()
                .is_none());
        }
        let unreadable: [&[u8]; 4] = [
            b"<html>",
            b"",
            b"{}",
            br#"{"thread":{"$type":"app.bsky.feed.defs#somethingNew"}}"#,
        ];
        for unreadable in unreadable {
            assert!(
                post_card(base.clone(), &missing, 200, unreadable).is_err(),
                "{}",
                String::from_utf8_lossy(unreadable)
            );
            assert!(profile_card(base.clone(), DID, 200, unreadable).is_err());
        }
        assert!(post_card(base.clone(), &missing, 400, b"<html>").is_err());
        assert!(unknown_handle(
            br#"{"error":"InvalidRequest","message":"Unable to resolve handle"}"#
        ));
        assert!(!unknown_handle(b"<html>bad request</html>"));
        assert!(!unknown_handle(br#"{"error":"RateLimitExceeded"}"#));

        let doc = profile_card(base, DID, 200, &read("bsky-profile-bsky-app.json"))
            .unwrap()
            .unwrap();
        crate::sources::kit::checked_doc(&Bluesky, &doc);
        assert_eq!(doc.type_name, "Person");
        assert_eq!(doc.name.as_deref(), Some("Bluesky"));
        assert_eq!(doc.attributes["handle"], "bsky.app");
        assert_eq!(doc.attributes["followers"], "35309351");
    }
}
