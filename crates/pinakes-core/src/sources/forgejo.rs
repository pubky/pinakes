//! Forgejo and Gitea instances (Codeberg, gitea.com and any other): repositories, branches,
//! tags, releases and files, read from the instance's API (`/api/v1/repos/…`), never from its
//! pages (Codeberg answers deep pages with a bot challenge, which is never solved). No key;
//! Codeberg allows 2,000 requests per 10 minutes. Another host is asked once a day, for a
//! `/src/…` link, whether it runs Forgejo or Gitea (`/api/v1/version`); one that does not gets
//! ordinary web cards.
use super::{list, text, web_url, Budget, Context, Declined, Example, HostMemo, Source};
use crate::{model::ResourceMeta, resolver::egress::FetchOptions};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::LazyLock;

pub struct Forgejo;

/// Which hosts answered as Forgejo or Gitea, and which did not.
static INSTANCES: LazyLock<HostMemo> = LazyLock::new(HostMemo::default);

/// Instances known without asking; their repository pages and release links are read too.
const KNOWN: &[&str] = &["codeberg.org", "gitea.com"];

/// First path segments that are the instance's own pages, never an owner.
const RESERVED: &[&str] = &[
    "-",
    ".well-known",
    "admin",
    "api",
    "assets",
    "attachments",
    "avatars",
    "captcha",
    "explore",
    "issues",
    "login",
    "metrics",
    "milestones",
    "notifications",
    "org",
    "pulls",
    "repo",
    "user",
    "v2",
];

/// How many leading segments of `src/{branch|tag}/…` are tried as the ref name: a branch name
/// can contain `/`, so the split is asked of the API, shortest first. A link with more, none of
/// them a ref, is declined: the ref may be a longer name.
const MAX_REF_SEGMENTS: usize = 3;

fn name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
fn sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}
/// One segment of a ref or a path, as it appears in the link (percent-encoded).
fn segment(value: &str) -> bool {
    !value.is_empty() && value.len() <= 255 && value != "." && value != ".."
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefKind {
    Branch,
    Tag,
    Commit,
}

impl RefKind {
    fn of(value: &str) -> Option<Self> {
        Some(match value {
            "branch" => Self::Branch,
            "tag" => Self::Tag,
            "commit" => Self::Commit,
            _ => return None,
        })
    }
    fn segment(self) -> &'static str {
        match self {
            Self::Branch => "branch",
            Self::Tag => "tag",
            Self::Commit => "commit",
        }
    }
}

/// What a repository link names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Object {
    Repo,
    /// `src/{branch|tag|commit}/{ref}[/{path}]`: the ref and the path, not yet split.
    At {
        kind: RefKind,
        rest: Vec<String>,
    },
    /// `releases/tag/{tag}`.
    Release {
        tag: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub object: Object,
}

impl Target {
    pub fn of_uri(uri: &str) -> Option<Self> {
        let url = super::kit::web_url(uri)?;
        if url.scheme() != "https" || url.port().is_some() {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
        let [owner, repo, rest @ ..] = segments.as_slice() else {
            return None;
        };
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        if RESERVED.contains(&owner.to_ascii_lowercase().as_str()) || !name(owner) || !name(repo) {
            return None;
        }
        let object = match rest {
            [] => Object::Repo,
            ["src", kind, rest @ ..] if !rest.is_empty() && rest.len() <= 40 => {
                let kind = RefKind::of(kind)?;
                if !rest.iter().all(|s| segment(s)) || (kind == RefKind::Commit && !sha(rest[0])) {
                    return None;
                }
                Object::At {
                    kind,
                    rest: rest.iter().map(|s| (*s).to_owned()).collect(),
                }
            }
            ["releases", "tag", tag] if segment(tag) => Object::Release {
                tag: (*tag).to_owned(),
            },
            _ => return None,
        };
        Some(Self {
            host,
            owner: (*owner).to_owned(),
            repo: repo.to_owned(),
            object,
        })
    }
    /// The repository's page.
    pub fn page(&self) -> String {
        format!("https://{}/{}/{}", self.host, self.owner, self.repo)
    }
    /// The repository in the API.
    pub fn api(&self) -> String {
        format!(
            "https://{}/api/v1/repos/{}/{}",
            self.host, self.owner, self.repo
        )
    }
    /// The (ref, path) splits to try, shortest ref first; a commit's ref is its first segment.
    pub fn splits(&self) -> Vec<(String, String)> {
        let Object::At { kind, rest } = &self.object else {
            return vec![];
        };
        let most = if *kind == RefKind::Commit {
            1
        } else {
            rest.len().min(MAX_REF_SEGMENTS)
        };
        (1..=most)
            .map(|n| (rest[..n].join("/"), rest[n..].join("/")))
            .collect()
    }
    /// Whether the ref may be longer than any split `splits` tries: the link has more leading
    /// segments that could be the branch or tag than `MAX_REF_SEGMENTS`.
    fn longer_ref(&self) -> bool {
        match &self.object {
            Object::At { kind, rest } => *kind != RefKind::Commit && rest.len() > MAX_REF_SEGMENTS,
            _ => false,
        }
    }
    /// Whether only a Forgejo or Gitea instance has links of this shape:
    /// `src/{branch|tag|commit}/…`. A bare `/{owner}/{repo}` and `releases/tag/{tag}`, which is
    /// GitHub's release link shape too, are read on known instances and on hosts that answered
    /// as one.
    fn distinctive(&self) -> bool {
        matches!(self.object, Object::At { .. })
    }
}

/// The API's commits touching `path` at `reference`, newest first, one only.
pub fn commits_url(target: &Target, reference: &str, path: &str) -> String {
    let mut url = url::Url::parse(&format!("{}/commits", target.api())).expect("valid base");
    let mut query = url.query_pairs_mut();
    query.append_pair("sha", &decode(reference));
    if !path.is_empty() {
        query.append_pair("path", &decode(path));
    }
    query
        .append_pair("limit", "1")
        .append_pair("stat", "false")
        .append_pair("files", "false")
        .append_pair("verification", "false");
    drop(query);
    url.into()
}
fn decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

/// The first line of a commit or tag message.
fn headline(value: &Value) -> Option<String> {
    let line = super::without_addresses(text(value)?.lines().next()?.trim());
    (!line.is_empty()).then(|| line.chars().take(200).collect())
}

fn json(body: &[u8]) -> Result<Value> {
    serde_json::from_slice(body).context("the instance answered no JSON")
}

fn insert(doc: &mut ResourceMeta, facts: Vec<(&str, Option<String>)>) {
    for (key, value) in facts {
        if let Some(value) = value {
            doc.attributes.insert(key.into(), value);
        }
    }
}

/// A repository's card from `/api/v1/repos/{owner}/{repo}`.
pub fn repo_card(mut doc: ResourceMeta, host: &str, body: &[u8]) -> Result<ResourceMeta> {
    let v = json(body)?;
    let full = text(&v["full_name"]).context("no repository name")?;
    let page = text(&v["html_url"])
        .filter(|u| web_url(u).is_some_and(|u| u.host_str() == Some(host)))
        .context("no repository page")?;
    doc.set_type("SoftwareSourceCode");
    doc.name = Some(full);
    doc.description = text(&v["description"])
        .map(|d| super::without_addresses(&d))
        .filter(|d| !d.is_empty());
    doc.image = text(&v["avatar_url"]).filter(|u| web_url(u).is_some());
    let topics: Vec<String> = v["topics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(text)
        .collect();
    let count = |key: &str| v[key].as_u64().map(|n| n.to_string());
    insert(
        &mut doc,
        vec![
            ("stars", count("stars_count")),
            ("forks", count("forks_count")),
            ("language", text(&v["language"])),
            ("topics", list(&topics)),
            ("default_branch", text(&v["default_branch"])),
            ("updated", text(&v["updated_at"])),
            ("archived", (v["archived"] == true).then(|| "true".into())),
            (
                "mirror_of",
                text(&v["original_url"]).filter(|_| v["mirror"] == true),
            ),
            (
                "fork_of",
                text(&v["parent"]["full_name"]).filter(|_| v["fork"] == true),
            ),
            (
                "website",
                text(&v["website"]).filter(|u| web_url(u).is_some()),
            ),
            ("page_url", Some(page.clone())),
        ],
    );
    doc.source_root = Some(page);
    Ok(doc)
}

/// A branch's or tag's card, from `/branches/{name}` or `/tags/{name}`.
pub fn ref_card(
    mut doc: ResourceMeta,
    target: &Target,
    kind: RefKind,
    reference: &str,
    body: &[u8],
) -> Result<ResourceMeta> {
    let v = json(body)?;
    let commit = &v["commit"];
    let (sha, date, message) = match kind {
        RefKind::Tag => (
            text(&commit["sha"]),
            text(&commit["created"]),
            headline(&v["message"]),
        ),
        _ => (
            text(&commit["id"]),
            text(&commit["timestamp"]),
            headline(&commit["message"]),
        ),
    };
    anyhow::ensure!(sha.is_some(), "no commit for the {}", kind.segment());
    doc.set_type("SoftwareSourceCode");
    doc.name = Some(format!(
        "{}/{} · {}",
        target.owner,
        target.repo,
        decode(reference)
    ));
    doc.description = message;
    let root = format!("{}/src/{}/{reference}", target.page(), kind.segment());
    insert(
        &mut doc,
        vec![
            ("repository", Some(target.page())),
            (kind.segment(), Some(decode(reference))),
            ("commit", sha),
            ("committed", date),
            ("page_url", Some(root.clone())),
        ],
    );
    doc.source_root = Some(root);
    Ok(doc)
}

/// A file's or directory's card from its latest commit (`/commits?sha={ref}&path={path}`), or
/// `None` when nothing at that ref touches the path. With no path it is the tree at a commit.
pub fn file_card(
    mut doc: ResourceMeta,
    target: &Target,
    kind: RefKind,
    reference: &str,
    path: &str,
    status: u16,
    body: &[u8],
) -> Result<Option<ResourceMeta>> {
    let Some(body) = super::kit::body(status, body, &[404])? else {
        return Ok(None);
    };
    let v = json(body)?;
    let Some(last) = v.as_array().and_then(|a| a.first()) else {
        return Ok(None);
    };
    doc.set_type("SoftwareSourceCode");
    let repo = format!("{}/{}", target.owner, target.repo);
    doc.name = Some(if path.is_empty() {
        format!(
            "{repo} · {}",
            reference.chars().take(10).collect::<String>()
        )
    } else {
        format!("{} · {repo}", decode(path))
    });
    doc.description = headline(&last["commit"]["message"]);
    let mut root = format!("{}/src/{}/{reference}", target.page(), kind.segment());
    if !path.is_empty() {
        root = format!("{root}/{path}");
    }
    insert(
        &mut doc,
        vec![
            ("repository", Some(target.page())),
            (kind.segment(), Some(decode(reference))),
            ("path", Some(decode(path)).filter(|p| !p.is_empty())),
            ("commit", text(&last["sha"])),
            ("committed", text(&last["created"])),
            ("page_url", Some(root.clone())),
        ],
    );
    doc.source_root = Some(root);
    Ok(Some(doc))
}

/// A release's card from `/releases/tags/{tag}`.
pub fn release_card(
    mut doc: ResourceMeta,
    target: &Target,
    tag: &str,
    body: &[u8],
) -> Result<ResourceMeta> {
    let v = json(body)?;
    let tag_name = text(&v["tag_name"]).context("no release tag")?;
    anyhow::ensure!(
        tag_name == decode(tag),
        "the instance answered for another release"
    );
    doc.set_type("SoftwareSourceCode");
    let title = text(&v["name"]).unwrap_or_else(|| tag_name.clone());
    doc.name = Some(format!("{}/{} {title}", target.owner, target.repo));
    doc.description = text(&v["body"])
        .map(|b| super::markdown_excerpt(&b))
        .filter(|b| !b.is_empty());
    let root = format!("{}/releases/tag/{tag}", target.page());
    insert(
        &mut doc,
        vec![
            ("repository", Some(target.page())),
            ("tag", Some(tag_name)),
            ("published", text(&v["published_at"])),
            (
                "prerelease",
                (v["prerelease"] == true).then(|| "true".into()),
            ),
            ("page_url", Some(root.clone())),
        ],
    );
    doc.source_root = Some(root);
    Ok(doc)
}

/// Whether `/api/v1/version` answered as Forgejo and Gitea do: exactly `{"version": "…"}`, the
/// value a version (`1.22.0`, `11.0.1+gitea-1.22.0`, `16.0.0-dev-785-465b60ef+gitea-1.22.0`).
pub fn is_instance(status: u16, body: &[u8]) -> bool {
    status == 200
        && serde_json::from_slice::<serde_json::Map<String, Value>>(body)
            .ok()
            .is_some_and(|m| {
                m.len() == 1
                    && m.get("version")
                        .and_then(Value::as_str)
                        .is_some_and(version)
            })
}
fn version(v: &str) -> bool {
    let core = v.split(['+', '-']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    v.len() <= 100
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._".contains(&b))
        && (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| (1..=6).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

#[async_trait]
impl Source for Forgejo {
    fn name(&self) -> &'static str {
        "forgejo"
    }
    fn e2e(&self) -> Option<super::E2e> {
        use super::{E2e, E2eAnswer, E2eSample};
        Some(E2e {
            samples: &[E2eSample {
                kind: "forgejo",
                uri: "https://codeberg.org/forgejo/forgejo",
                card_type: "SoftwareSourceCode",
                group_with: None,
            }],
            answers: &[E2eAnswer {
                host: "codeberg.org",
                path: "/api/v1/repos/forgejo/forgejo",
                query: &[],
                header: None,
                content_type: "application/json",
                file: "repo-forgejo.json",
            }],
        })
    }
    fn reads(&self, uri: &str) -> bool {
        Target::of_uri(uri).is_some_and(|t| match INSTANCES.get(&t.host) {
            Some(known) => known,
            None => KNOWN.contains(&t.host.as_str()) || t.distinctive(),
        })
    }
    /// A probe of a host not yet known that gets no answer fails the read only where the link
    /// has a stored card (`Context::has_card`), which then stays.
    fn asks_for_card(&self) -> bool {
        true
    }
    fn alias_root(&self, uri: &str) -> Option<String> {
        // `{repo}.git` names the repository, on the instances known without asking.
        let t = Target::of_uri(uri)?;
        if t.object != Object::Repo || !KNOWN.contains(&t.host.as_str()) {
            return None;
        }
        let root = t.page();
        let (_, normalized, _) = crate::model::identity(uri).ok()?;
        (root != normalized).then_some(root)
    }
    fn facts(&self) -> &'static [&'static str] {
        &[
            "stars",
            "forks",
            "language",
            "topics",
            "default_branch",
            "updated",
            "archived",
            "mirror_of",
            "fork_of",
            "website",
            "repository",
            "branch",
            "tag",
            "commit",
            "committed",
            "path",
            "published",
            "prerelease",
            "page_url",
        ]
    }
    fn budgets(&self) -> &'static [Budget] {
        // Codeberg: 2,000 requests per 10 minutes.
        &[("codeberg.org", 2.0)]
    }
    fn examples(&self) -> &'static [Example] {
        &[
            Example {
                uri: "https://codeberg.org/forgejo/forgejo",
                card_type: "SoftwareSourceCode",
            },
            Example {
                uri: "https://codeberg.org/forgejo/forgejo/src/branch/forgejo/README.md",
                card_type: "SoftwareSourceCode",
            },
            Example {
                uri: "https://codeberg.org/forgejo/forgejo/releases/tag/v11.0.1",
                card_type: "SoftwareSourceCode",
            },
        ]
    }
    async fn resolve(&self, cx: &Context<'_>, uri: &str) -> Result<ResourceMeta> {
        let target = Target::of_uri(uri).context("not a repository link")?;
        let host = target.host.clone();
        let json = FetchOptions::json();
        match INSTANCES.get(&host) {
            Some(false) => return Err(Declined.into()),
            Some(true) => {}
            None if KNOWN.contains(&host.as_str()) => {}
            None => {
                // Any other answer means "not an instance" for the memo's day. This daemon's own
                // host budget waits. Where the link has a stored card, every failure but a refusal
                // (`resolver::refusal`: a wall, the egress policy) fails the read and the card
                // stays. Without one, a busy answer (a 429, a 408, a server error) and a read that
                // got no answer (`unanswered`: a timeout, a failed connection or name lookup) give
                // an ordinary web card for now and nothing is remembered; any other failure (an
                // answer the fetch refuses or cannot read) means "not an instance" for the day.
                let is = match cx
                    .fetch(&format!("https://{host}/api/v1/version"), &json)
                    .await
                {
                    Ok(f) => is_instance(f.status, &f.body),
                    Err(e) if super::own_rate_limit(&e) => return Err(e),
                    Err(e) if !crate::resolver::refusal(&e) && cx.has_card(uri) => return Err(e),
                    Err(e)
                        if e.is::<crate::resolver::RetryLater>()
                            || crate::resolver::unanswered(&e) =>
                    {
                        return Err(Declined.into())
                    }
                    Err(_) => false,
                };
                INSTANCES.set(&host, is);
                if !is {
                    return Err(Declined.into());
                }
            }
        }
        let doc = match &target.object {
            Object::Repo => {
                let f = cx.fetch(&target.api(), &json).await?;
                match f.status {
                    200 => Some(repo_card(cx.card(uri, self), &host, &f.body)?),
                    404 if KNOWN.contains(&host.as_str()) => None,
                    // A page shaped like a repository on a learned host may be any page.
                    404 => return Err(Declined.into()),
                    s => anyhow::bail!("the instance answered {s}"),
                }
            }
            Object::Release { tag } => {
                let url = format!("{}/releases/tags/{tag}", target.api());
                let f = cx.fetch(&url, &json).await?;
                match f.status {
                    200 => Some(release_card(cx.card(uri, self), &target, tag, &f.body)?),
                    404 => None,
                    s => anyhow::bail!("the instance answered {s}"),
                }
            }
            Object::At { kind, .. } => {
                let mut found = None;
                for (reference, path) in target.splits() {
                    if *kind == RefKind::Commit {
                        found = Some((reference, path, None));
                        break;
                    }
                    let url = match kind {
                        RefKind::Tag => format!("{}/tags/{reference}", target.api()),
                        _ => format!("{}/branches/{reference}", target.api()),
                    };
                    let f = cx.fetch(&url, &json).await?;
                    match f.status {
                        200 => {
                            found = Some((reference, path, Some(f.body)));
                            break;
                        }
                        404 => continue,
                        s => anyhow::bail!("the instance answered {s}"),
                    }
                }
                match found {
                    // The ref may be one of the longer names not tried: the page's web card.
                    None if target.longer_ref() => return Err(Declined.into()),
                    None => None,
                    Some((reference, path, Some(body))) if path.is_empty() => Some(ref_card(
                        cx.card(uri, self),
                        &target,
                        *kind,
                        &reference,
                        &body,
                    )?),
                    Some((reference, path, _)) => {
                        let f = cx
                            .fetch(&commits_url(&target, &reference, &path), &json)
                            .await?;
                        file_card(
                            cx.card(uri, self),
                            &target,
                            *kind,
                            &reference,
                            &path,
                            f.status,
                            &f.body,
                        )?
                    }
                }
            }
        };
        let mut doc = doc.unwrap_or_else(|| cx.missing(uri, self));
        doc.site = host;
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(file: &str) -> Vec<u8> {
        crate::sources::fixture::read("forgejo", file)
    }
    fn base(uri: &str) -> ResourceMeta {
        ResourceMeta::new(uri, "forgejo", 3600)
    }
    fn target(uri: &str) -> Target {
        Target::of_uri(uri).unwrap()
    }

    #[test]
    fn addresses() {
        let repo = target("https://codeberg.org/forgejo/forgejo.git");
        assert_eq!(
            (repo.owner.as_str(), repo.repo.as_str(), &repo.object),
            ("forgejo", "forgejo", &Object::Repo)
        );
        assert_eq!(
            repo.api(),
            "https://codeberg.org/api/v1/repos/forgejo/forgejo"
        );
        assert_eq!(
            Forgejo
                .alias_root("https://codeberg.org/forgejo/forgejo.git")
                .as_deref(),
            Some("https://codeberg.org/forgejo/forgejo")
        );
        assert_eq!(
            Forgejo.alias_root("https://codeberg.org/forgejo/forgejo"),
            None
        );
        // Another host's `.git` is not merged before it answers as an instance.
        assert_eq!(Forgejo.alias_root("https://git.example.org/a/b.git"), None);

        let file =
            target("https://codeberg.org/forgejo/forgejo/src/branch/v11.0/forgejo/README.md");
        assert_eq!(
            file.splits(),
            [
                ("v11.0".to_owned(), "forgejo/README.md".to_owned()),
                ("v11.0/forgejo".to_owned(), "README.md".to_owned()),
                ("v11.0/forgejo/README.md".to_owned(), String::new()),
            ]
        );
        let commit = target("https://codeberg.org/forgejo/forgejo/src/commit/cf64767a/docs/a.md");
        assert_eq!(
            commit.splits(),
            [("cf64767a".to_owned(), "docs/a.md".to_owned())]
        );
        assert_eq!(
            target("https://codeberg.org/forgejo/forgejo/releases/tag/v11.0.1").object,
            Object::Release {
                tag: "v11.0.1".into()
            }
        );

        // Repository pages are read on known instances; the `src/…` shapes on any host.
        assert!(Forgejo.reads("https://codeberg.org/forgejo/forgejo"));
        assert!(Forgejo.reads("https://gitea.com/gitea/tea"));
        assert!(!Forgejo.reads("https://example.org/about/team"));
        assert!(Forgejo.reads("https://git.example.org/a/b/src/branch/main/x.rs"));
        for uri in [
            "https://codeberg.org/explore/repos",
            "https://codeberg.org/user/login",
            "https://codeberg.org/forgejo/forgejo/issues/1",
            "https://codeberg.org/forgejo/forgejo/src/commit/zzz/a",
            "https://codeberg.org/forgejo/forgejo/src/branch",
            "https://codeberg.org/forgejo/forgejo/src/blob/main/a",
            "http://codeberg.org/forgejo/forgejo",
            "https://codeberg.org:8443/forgejo/forgejo",
            "https://codeberg.org/.hidden/forgejo",
        ] {
            assert!(!Forgejo.reads(uri), "{uri}");
        }
    }

    #[test]
    fn detection() {
        assert!(is_instance(200, &read("codeberg-version.json")));
        assert!(is_instance(200, &read("gitea-version.json")));
        assert!(!is_instance(410, &read("not-forgejo-version.html")));
        assert!(!is_instance(200, b"<html>"));
        assert!(!is_instance(200, b"{\"version\":\"\"}"));
        // Only Forgejo's and Gitea's exact answer: one field, a version.
        assert!(!is_instance(200, b"{\"version\":\"x\"}"));
        assert!(!is_instance(200, b"{\"version\":\"1.0\",\"name\":\"app\"}"));
        assert!(!is_instance(200, b"{\"version\":\"v2\"}"));
        assert!(is_instance(200, b"{\"version\":\"1.22.0\"}"));
    }

    #[test]
    fn repository() {
        let uri = "https://codeberg.org/forgejo/forgejo";
        let doc = repo_card(base(uri), "codeberg.org", &read("repo-forgejo.json")).unwrap();
        crate::sources::kit::checked_doc(&Forgejo, &doc);
        assert_eq!(doc.type_name, "SoftwareSourceCode");
        assert_eq!(doc.name.as_deref(), Some("forgejo/forgejo"));
        assert_eq!(doc.description.as_deref(), Some("Beyond coding. We forge."));
        let a = &doc.attributes;
        assert_eq!(a["language"], "Go");
        assert_eq!(a["default_branch"], "forgejo");
        assert_eq!(a["topics"], "forge; forgejo; git; self-hosted");
        // A migrated repository that is not a mirror names no mirror source.
        assert!(!a.contains_key("mirror_of"));
        assert!(!a.contains_key("archived"));
        assert_eq!(doc.source_root.as_deref(), Some(uri));
        // The page must be on the host asked.
        assert!(repo_card(base(uri), "gitea.com", &read("repo-forgejo.json")).is_err());
        assert!(repo_card(base(uri), "codeberg.org", &read("repo-missing.json")).is_err());
    }

    /// A card never publishes an address: a repository's description loses one.
    #[test]
    fn a_description_holds_no_address() {
        let uri = "https://codeberg.org/forgejo/forgejo";
        let mut record: Value = serde_json::from_slice(&read("repo-forgejo.json")).unwrap();
        record["description"] = "A forge. Write to ann@example.org for help".into();
        let record = serde_json::to_vec(&record).unwrap();
        let doc = repo_card(base(uri), "codeberg.org", &record).unwrap();
        assert_eq!(
            doc.description.as_deref(),
            Some("A forge. Write to for help")
        );
    }

    #[test]
    fn branches_tags_and_files() {
        let t = target("https://codeberg.org/forgejo/forgejo/src/branch/forgejo");
        let doc = ref_card(
            base("x"),
            &t,
            RefKind::Branch,
            "forgejo",
            &read("branch-forgejo.json"),
        )
        .unwrap();
        crate::sources::kit::checked_doc(&Forgejo, &doc);
        assert_eq!(doc.name.as_deref(), Some("forgejo/forgejo · forgejo"));
        assert_eq!(doc.attributes["branch"], "forgejo");
        assert_eq!(doc.attributes["commit"].len(), 40);
        assert_eq!(
            doc.source_root.as_deref(),
            Some("https://codeberg.org/forgejo/forgejo/src/branch/forgejo")
        );

        let t = target("https://codeberg.org/forgejo/forgejo/src/tag/v11.0.1");
        let doc = ref_card(
            base("x"),
            &t,
            RefKind::Tag,
            "v11.0.1",
            &read("tag-v11.0.1.json"),
        )
        .unwrap();
        crate::sources::kit::checked_doc(&Forgejo, &doc);
        assert_eq!(doc.attributes["tag"], "v11.0.1");
        assert_eq!(doc.attributes["committed"], "2025-05-02T06:26:31Z");
        assert!(doc
            .description
            .unwrap()
            .starts_with("[v11.0/forgejo] fix(sec)"));

        let t = target("https://codeberg.org/forgejo/forgejo/src/branch/v11.0/forgejo/README.md");
        assert_eq!(
            commits_url(&t, "v11.0/forgejo", "README.md"),
            "https://codeberg.org/api/v1/repos/forgejo/forgejo/commits?sha=v11.0%2Fforgejo&path=README.md&limit=1&stat=false&files=false&verification=false"
        );
        let doc = file_card(
            base("x"),
            &t,
            RefKind::Branch,
            "v11.0/forgejo",
            "README.md",
            200,
            &read("commits-v11-readme.json"),
        )
        .unwrap()
        .unwrap();
        crate::sources::kit::checked_doc(&Forgejo, &doc);
        assert_eq!(doc.name.as_deref(), Some("README.md · forgejo/forgejo"));
        assert_eq!(doc.attributes["path"], "README.md");
        assert_eq!(doc.attributes["branch"], "v11.0/forgejo");
        assert_eq!(
            doc.source_root.as_deref(),
            Some("https://codeberg.org/forgejo/forgejo/src/branch/v11.0/forgejo/README.md")
        );
        // No author email reaches the card.
        assert!(!serde_json::to_string(&doc).unwrap().contains('@'));
        assert!(file_card(
            base("x"),
            &t,
            RefKind::Branch,
            "forgejo",
            "NOPE.md",
            404,
            &read("commits-missing.json")
        )
        .unwrap()
        .is_none());
        assert!(
            file_card(base("x"), &t, RefKind::Branch, "forgejo", "a", 200, b"[]")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn releases() {
        let t = target("https://codeberg.org/forgejo/forgejo/releases/tag/v11.0.1");
        let doc = release_card(base("x"), &t, "v11.0.1", &read("release-v11.0.1.json")).unwrap();
        crate::sources::kit::checked_doc(&Forgejo, &doc);
        assert_eq!(doc.name.as_deref(), Some("forgejo/forgejo v11.0.1"));
        assert_eq!(doc.attributes["tag"], "v11.0.1");
        assert!(doc.attributes.contains_key("published"));
        assert!(release_card(base("x"), &t, "v11.0.2", &read("release-v11.0.1.json")).is_err());
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::*;
    use crate::{model::Status, sources::fixture};

    const JSON: &str = "application/json";
    fn read(file: &str) -> Vec<u8> {
        fixture::read("forgejo", file)
    }
    const API: &str = "https://codeberg.org/api/v1/repos/forgejo/forgejo";

    #[tokio::test(start_paused = true)]
    async fn a_branch_with_a_slash_is_found_by_asking() {
        let (egress, recorded) = fixture::egress(vec![
            (&format!("{API}/branches/v11.0"), 404, JSON, read("branch-v11.0.json")),
            (
                &format!("{API}/branches/v11.0/forgejo"),
                200,
                JSON,
                read("branch-v11.0-forgejo.json"),
            ),
            (
                &format!("{API}/commits?sha=v11.0%2Fforgejo&path=README.md&limit=1&stat=false&files=false&verification=false"),
                200,
                JSON,
                read("commits-v11-readme.json"),
            ),
        ]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let uri = "https://codeberg.org/forgejo/forgejo/src/branch/v11.0/forgejo/README.md";
        let doc = Forgejo.resolve(&cx, uri).await.unwrap();
        assert_eq!(doc.name.as_deref(), Some("README.md · forgejo/forgejo"));
        assert_eq!(doc.attributes["branch"], "v11.0/forgejo");
        assert_eq!(doc.site, "codeberg.org");
        // Codeberg is known: no version question; two splits tried, then the commits.
        assert_eq!(recorded.asked().len(), 3);

        // A path nothing touches is missing.
        let doc = Forgejo
            .resolve(
                &cx,
                "https://codeberg.org/forgejo/forgejo/src/branch/v11.0/forgejo/NOPE.md",
            )
            .await
            .unwrap();
        assert_eq!(doc.status, Status::Missing);
    }

    /// A branch no tried split finds is `missing` only when every split was tried. A link with
    /// more segments may name a longer branch, so its page gets a web card.
    #[tokio::test(start_paused = true)]
    async fn a_branch_longer_than_the_splits_tried_is_declined() {
        let routes: Vec<String> = [
            "dependabot",
            "dependabot/npm_and_yarn",
            "dependabot/npm_and_yarn/babel",
        ]
        .iter()
        .map(|name| format!("{API}/branches/{name}"))
        .collect();
        let (egress, recorded) = fixture::egress(
            routes
                .iter()
                .map(|url| (url.as_str(), 404, JSON, read("branch-v11.0.json")))
                .collect(),
        );
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let page = "https://codeberg.org/forgejo/forgejo/src/branch/dependabot/npm_and_yarn/babel";
        let answer = Forgejo.resolve(&cx, &format!("{page}/core-7.26.0")).await;
        assert_eq!(recorded.asked(), routes);
        assert!(
            answer.is_err_and(|e| e.is::<Declined>()),
            "a branch of four segments was not tried, yet the link is not declined"
        );
        // Every split of three segments was tried: the instance has no such branch.
        let doc = Forgejo.resolve(&cx, page).await.unwrap();
        assert_eq!(doc.status, Status::Missing);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_host_is_asked_once_and_remembered() {
        let (egress, recorded) = fixture::egress(vec![
            (
                "https://not-a-forge.example/api/v1/version",
                410,
                "text/html",
                read("not-forgejo-version.html"),
            ),
            (
                "https://forge.example/api/v1/version",
                200,
                JSON,
                read("codeberg-version.json"),
            ),
            (
                "https://forge.example/api/v1/repos/forgejo/forgejo/releases/tags/v11.0.1",
                200,
                JSON,
                read("release-v11.0.1.json"),
            ),
        ]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let other = "https://not-a-forge.example/a/b/src/branch/main/x.rs";
        assert!(Forgejo.reads(other));
        let error = Forgejo.resolve(&cx, other).await.unwrap_err();
        assert!(error.is::<Declined>());
        // Remembered: no second question, and the links are no longer claimed.
        assert!(!Forgejo.reads(other));
        assert!(Forgejo
            .resolve(&cx, other)
            .await
            .unwrap_err()
            .is::<Declined>());
        assert_eq!(recorded.asked().len(), 1);

        let release = "https://forge.example/forgejo/forgejo/releases/tag/v11.0.1";
        let doc = Forgejo.resolve(&cx, release).await.unwrap();
        assert_eq!(doc.attributes["tag"], "v11.0.1");
        assert_eq!(doc.site, "forge.example");
        // Its repository pages are read from now on; one the API does not know is any page of
        // the site, and gets a web card.
        assert!(Forgejo.reads("https://forge.example/forgejo/forgejo"));
        let page = "https://forge.example/blog/a-post";
        assert!(Forgejo
            .resolve(&cx, page)
            .await
            .unwrap_err()
            .is::<Declined>());
    }

    /// `releases/tag/{tag}` is GitHub's release link shape too: it is read on known instances
    /// and on a host that answered as one, never on a host not asked yet.
    #[tokio::test(start_paused = true)]
    async fn a_release_link_is_read_on_instances_only() {
        let release = "https://releases.example/a/b/releases/tag/v1";
        for uri in ["https://github.com/o/r/releases/tag/v1", release] {
            assert!(!Forgejo.reads(uri), "{uri}");
        }
        assert!(Forgejo.reads("https://codeberg.org/forgejo/forgejo/releases/tag/v11.0.1"));
        // A `src/…` link is read on any host, which is asked whether it is an instance.
        let (egress, _) = fixture::egress(vec![
            (
                "https://releases.example/api/v1/version",
                200,
                JSON,
                read("gitea-version.json"),
            ),
            (
                "https://releases.example/api/v1/repos/a/b/branches/main",
                200,
                JSON,
                read("branch-forgejo.json"),
            ),
        ]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let branch = "https://releases.example/a/b/src/branch/main";
        assert!(Forgejo.reads(branch));
        let doc = Forgejo.resolve(&cx, branch).await.unwrap();
        assert_eq!(doc.attributes["branch"], "main");
        assert!(Forgejo.reads(release));
    }

    /// A probe that got no answer (the host's name did not resolve) leaves the host unjudged:
    /// a link with a stored card fails the read, so the card stays; one without gets an ordinary
    /// web card for now. Either way the next read asks again.
    #[tokio::test(start_paused = true)]
    async fn a_probe_without_an_answer_is_not_remembered() {
        let (egress, recorded) = fixture::egress_without_name("unresolved.example", vec![]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let link = "https://unresolved.example/a/b/src/branch/main";
        assert!(Forgejo.reads(link));
        let error = Forgejo.resolve(&cx, link).await.unwrap_err();
        assert!(error.is::<Declined>(), "{error:#}");
        assert_eq!(INSTANCES.get("unresolved.example"), None);
        let stored = crate::sources::Stored::card(link);
        let error = crate::sources::with_stored(stored, Forgejo.resolve(&cx, link))
            .await
            .unwrap_err();
        assert_eq!(crate::resolver::error_class(&error), "dns", "{error:#}");
        assert_eq!(INSTANCES.get("unresolved.example"), None);
        assert!(recorded.asked().is_empty());
    }

    /// A probe whose answer could not be read (a connection closed mid-answer) fails the read
    /// where the link has a stored card, which stays, and nothing is remembered; without one, the
    /// host is no instance for the day and the link gets an ordinary web card, as before.
    #[tokio::test(start_paused = true)]
    async fn an_unreadable_probe_keeps_a_stored_card() {
        let (egress, _) = fixture::egress_broken("broken.example", vec![]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let link = "https://broken.example/a/b/src/branch/main";
        let stored = crate::sources::Stored::card(link);
        let error = crate::sources::with_stored(stored, Forgejo.resolve(&cx, link))
            .await
            .unwrap_err();
        assert_eq!(crate::resolver::error_class(&error), "parse", "{error:#}");
        assert_eq!(INSTANCES.get("broken.example"), None);
        let error = Forgejo.resolve(&cx, link).await.unwrap_err();
        assert!(error.is::<Declined>(), "{error:#}");
        assert_eq!(INSTANCES.get("broken.example"), Some(false));
    }

    /// A busy host (a 429, a server error) is not judged: a link with a stored card fails the
    /// read, so the card stays; one without gets an ordinary web card for now.
    #[tokio::test(start_paused = true)]
    async fn a_busy_probe_is_not_remembered() {
        let (egress, recorded) = fixture::egress(vec![(
            "https://busy.example/api/v1/version",
            503,
            "text/html",
            b"<html>busy</html>".to_vec(),
        )]);
        let cx = Context {
            egress: &egress,
            ttl: 3600,
        };
        let link = "https://busy.example/a/b/src/branch/main";
        let error = Forgejo.resolve(&cx, link).await.unwrap_err();
        assert!(error.is::<Declined>(), "{error:#}");
        assert_eq!(INSTANCES.get("busy.example"), None);
        assert!(Forgejo.reads(link));
        let stored = crate::sources::Stored::card(link);
        let error = crate::sources::with_stored(stored, Forgejo.resolve(&cx, link))
            .await
            .unwrap_err();
        assert!(error.is::<crate::resolver::RetryLater>(), "{error:#}");
        assert_eq!(INSTANCES.get("busy.example"), None);
        assert!(!recorded.asked().is_empty());
    }
}
