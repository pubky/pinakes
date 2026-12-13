//! Software packages: crates.io, npm and PyPI pages from a package name, and the source
//! repository only when signed build provenance names it (crates.io trusted publishing, npm
//! SLSA provenance, PyPI trusted publishers, deps.dev `SLSA_ATTESTATION`). A package's
//! `repository` field is the publisher's claim and never joins anything. Software Heritage
//! adds its archive page for a repository it holds.
use super::{body, encode, plain, web_url, Found, Key, Link, Request};
use anyhow::{Context, Result};
use base64::Engine;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registry {
    Crates,
    Npm,
    PyPI,
}

/// A package on one registry, by its name as written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub registry: Registry,
    pub name: String,
}

fn crate_name(v: &str) -> bool {
    plain(v, 64, |c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && v.starts_with(|c: char| c.is_ascii_alphabetic())
}
fn npm_part(v: &str) -> bool {
    plain(v, 214, |c| c.is_ascii_alphanumeric() || "-._~".contains(c)) && !v.starts_with(['.', '_'])
}
fn npm_name(v: &str) -> bool {
    match v.strip_prefix('@').map(|s| s.split_once('/')) {
        Some(Some((scope, name))) => npm_part(scope) && npm_part(name),
        Some(None) => false,
        None => npm_part(v),
    }
}
fn pypi_name(v: &str) -> bool {
    plain(v, 200, |c| c.is_ascii_alphanumeric() || "-._".contains(c))
        && v.starts_with(|c: char| c.is_ascii_alphanumeric())
        && v.ends_with(|c: char| c.is_ascii_alphanumeric())
}

impl Package {
    pub fn new(registry: Registry, name: &str) -> Option<Self> {
        let ok = match registry {
            Registry::Crates => crate_name(name),
            Registry::Npm => npm_name(name),
            Registry::PyPI => pypi_name(name),
        };
        ok.then(|| Self {
            registry,
            name: name.to_owned(),
        })
    }

    /// The package of a registry or documentation page: `crates.io/crates/{n}`,
    /// `docs.rs/{n}`, `docs.rs/crate/{n}`, `lib.rs/crates/{n}`, `npmjs.com/package/{n}`,
    /// `jsdelivr.com/package/npm/{n}`, `pypi.org/project/{n}`.
    /// The package a registry or documentation page is about: the package's own page, or its
    /// page at one version (`/crates/rand/0.8.5`, `/package/semver/v/7.8.5`,
    /// `/project/urllib3/2.2.0/`, docs.rs's crate root at a version). A page under the package
    /// (a function's documentation, a source file, a dependency list) is another object and
    /// names no package.
    pub fn from_uri(uri: &str) -> Option<Self> {
        let url = web_url(uri)?;
        let host = url.host_str()?.trim_start_matches("www.");
        let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
        fn decoded(s: &str) -> Option<String> {
            percent_encoding::percent_decode_str(s)
                .decode_utf8()
                .ok()
                .map(|s| s.into_owned())
        }
        // A scoped npm name takes two segments (`@scope/name`, the `@` percent-encoded or not).
        fn npm<'a>(rest: &'a [&'a str]) -> Option<(String, &'a [&'a str])> {
            match rest {
                [scope, name, after @ ..] if scope.starts_with('@') || scope.starts_with("%40") => {
                    Some((format!("{}/{}", decoded(scope)?, decoded(name)?), after))
                }
                [name, after @ ..] => Some((decoded(name)?, after)),
                [] => None,
            }
        }
        let at_version = |after: &[&str]| {
            after.is_empty() || matches!(after, [v] if *v == "latest" || version_number(v))
        };
        let (registry, name) = match (host, segments.as_slice()) {
            ("crates.io", ["crates", name, after @ ..]) if at_version(after) => {
                (Registry::Crates, (*name).to_owned())
            }
            ("lib.rs", ["crates", name]) => (Registry::Crates, (*name).to_owned()),
            ("docs.rs", ["crate", name, after @ ..]) if at_version(after) => {
                (Registry::Crates, (*name).to_owned())
            }
            // docs.rs: the crate's page, its page at a version (`latest` too), or the crate's own
            // documentation index there (`/rand/latest/rand/`), never an item's page.
            ("docs.rs", [name, after @ ..])
                if !matches!(*name, "about" | "releases" | "crate" | "sitemap.xml")
                    && match after {
                        [] => true,
                        [v] | [v, _] if *v == "latest" || version_number(v) => after
                            .get(1)
                            .is_none_or(|index| index.replace('-', "_") == name.replace('-', "_")),
                        _ => false,
                    } =>
            {
                (Registry::Crates, (*name).to_owned())
            }
            ("npmjs.com", ["package", rest @ ..]) => {
                let (name, after) = npm(rest)?;
                match after {
                    [] => (Registry::Npm, name),
                    ["v", v] if version_number(v) => (Registry::Npm, name),
                    _ => return None,
                }
            }
            ("jsdelivr.com", ["package", "npm", rest @ ..]) => {
                let (name, after) = npm(rest)?;
                if !after.is_empty() {
                    return None;
                }
                (Registry::Npm, name)
            }
            ("pypi.org", ["project", name, after @ ..]) if at_version(after) => {
                (Registry::PyPI, (*name).to_owned())
            }
            _ => return None,
        };
        Self::new(registry, &name)
    }

    /// The join key. crates.io treats `-` and `_` and case as the same name; PyPI normalises
    /// names as in PEP 503; npm names are exact.
    pub fn key(&self) -> Key {
        match self.registry {
            Registry::Crates => {
                Key::new("crate", &self.name.to_ascii_lowercase().replace('_', "-"))
            }
            Registry::Npm => Key::new("npm", &self.name),
            Registry::PyPI => {
                let mut out = String::new();
                for c in self.name.chars() {
                    if "-_.".contains(c) {
                        if !out.ends_with('-') {
                            out.push('-');
                        }
                    } else {
                        out.push(c.to_ascii_lowercase());
                    }
                }
                Key::new("pypi", &out)
            }
        }
    }

    /// The package's pages, from the name alone.
    pub fn links(&self) -> Vec<Link> {
        let n = &self.name;
        let via = match self.registry {
            Registry::Crates => "crates",
            Registry::Npm => "npm",
            Registry::PyPI => "pypi",
        };
        let pages: Vec<(&str, String)> = match self.registry {
            Registry::Crates => vec![
                ("crates.io", format!("https://crates.io/crates/{n}")),
                ("Docs.rs", format!("https://docs.rs/{n}")),
                ("lib.rs", format!("https://lib.rs/crates/{n}")),
            ],
            Registry::Npm => vec![
                ("npm", format!("https://www.npmjs.com/package/{n}")),
                (
                    "jsDelivr",
                    format!("https://www.jsdelivr.com/package/npm/{n}"),
                ),
                ("unpkg", format!("https://unpkg.com/{n}/")),
            ],
            Registry::PyPI => vec![("PyPI", format!("https://pypi.org/project/{n}/"))],
        };
        pages
            .into_iter()
            .map(|(site, uri)| Link::new(site, uri, via))
            .collect()
    }
}

/// A source repository on a forge that build provenance can name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    host: &'static str,
    path: String,
}
impl Repo {
    /// `owner/name` (GitLab: `group/…/name`) on a known forge.
    pub fn new(host: &str, path: &str) -> Option<Self> {
        let host = match host.to_ascii_lowercase().as_str() {
            "github.com" | "github" => "github.com",
            "gitlab.com" | "gitlab" => "gitlab.com",
            _ => return None,
        };
        let path = path.trim_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        let parts: Vec<&str> = path.split('/').collect();
        // The forge's own pages (GitHub's `orgs/…`, `topics/…`; GitLab's `explore/…`,
        // `groups/…`) are not repositories.
        let first = parts[0].to_ascii_lowercase();
        let depth_ok = if host == "github.com" {
            parts.len() == 2 && !crate::sources::kit::GITHUB_RESERVED.contains(&first.as_str())
        } else {
            (2..=10).contains(&parts.len())
                && !crate::sources::kit::GITLAB_RESERVED.contains(&first.as_str())
        };
        (depth_ok
            && parts.iter().all(|p| {
                plain(p, 100, |c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                    // `-` starts GitLab's pages under a project (`group/project/-/issues/12`),
                    // and these did before it: such a page is not the repository.
                    && !matches!(
                        *p,
                        "." | ".."
                            | "-"
                            | "tree"
                            | "blob"
                            | "raw"
                            | "commits"
                            | "commit"
                            | "issues"
                            | "merge_requests"
                            | "wikis"
                            | "pipelines"
                            | "jobs"
                            | "tags"
                            | "branches"
                            | "releases"
                            | "snippets"
                            | "network"
                            | "graphs"
                            | "compare"
                            | "activity"
                            | "settings"
                    )
            }))
        .then(|| Self {
            host,
            path: path.to_owned(),
        })
    }
    /// A repository named by its address, e.g. `https://github.com/npm/node-semver`. A query that
    /// only picks a tab or marks where the link was shared from (`?tab=readme-ov-file`, the link
    /// GitHub's share button gives) and a fragment (`#readme`) leave it the repository's page;
    /// any other query is another page.
    pub fn from_url(value: &str) -> Option<Self> {
        let url = web_url(value)?;
        if url.scheme() != "https" || !super::harmless_query(&url) {
            return None;
        }
        Self::new(url.host_str()?, url.path())
    }
    pub fn url(&self) -> String {
        format!("https://{}/{}", self.host, self.path)
    }
    /// What a Wikidata source code repository URL (P1324) names on a forge: `None` for a value
    /// on another host (a project's own git server) or no URL; `Some(None)` for a GitHub or
    /// GitLab address that is no repository (an organization's page, a page under a
    /// repository); `Some(Some(repo))` for a repository, in any scheme editors write (`https:`,
    /// `http:`, `git:`, `ssh:`, `git+https:`), with or without `www.`, `.git`, a trailing slash,
    /// a query or a fragment. A value that is no URL but names GitHub or GitLab (scp-style
    /// `git@github.com:owner/name.git`) is a forge address that can't be read: `Some(None)`.
    pub fn of_value(value: &str) -> Option<Option<Self>> {
        let forge = || {
            let lower = value.to_ascii_lowercase();
            (lower.contains("github.com") || lower.contains("gitlab.com")).then_some(None)
        };
        let Some(url) = url::Url::parse(value.trim())
            .ok()
            .filter(|u| u.host_str().is_some())
        else {
            return forge();
        };
        let host = url.host_str()?.to_ascii_lowercase();
        let host = host.strip_prefix("www.").unwrap_or(&host);
        if !matches!(host, "github.com" | "gitlab.com") {
            return None;
        }
        let scheme_ok = matches!(url.scheme(), "https" | "http" | "git" | "ssh" | "git+https");
        Some(Self::new(host, url.path()).filter(|_| scheme_ok))
    }
    /// The one repository a Wikidata item's best-rank P1324 values name on GitHub or GitLab, by
    /// the rule of `hubs::wikidata::single`: a value that is no forge address (another host's
    /// copy, no URL) is left out first, and of the forge addresses ([`Repo::of_value`]), each
    /// repository counted once whatever its spelling, there must be exactly one. A forge address
    /// that reads as no repository (an organization's page) is one of them, another thing the
    /// item names: beside a repository it ties, and the item is not one repository's.
    pub fn of_values<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let forge: Vec<Option<Self>> = values.into_iter().filter_map(Self::of_value).collect();
        let key = crate::hubs::wikidata::single(
            forge.iter().map(|repo| repo.as_ref().map(Self::key)),
            |_| true,
        )??;
        forge.into_iter().flatten().find(|repo| repo.key() == key)
    }
    /// How Wikidata's editors write the repository's URL (P1324), all asked for in one search:
    /// over `https:` and `http:`, with and without `www.`, as the forge shows it, with `.git`, a
    /// trailing slash or both. The search ignores letter case.
    pub fn spellings(&self) -> Vec<String> {
        let (host, path) = (self.host, &self.path);
        let mut out = vec![];
        for scheme in ["https", "http"] {
            for www in ["", "www."] {
                for end in ["", ".git", "/", ".git/"] {
                    out.push(format!("{scheme}://{www}{host}/{path}{end}"));
                }
            }
        }
        out
    }
    /// Forges treat repository names without regard to case.
    pub fn key(&self) -> Key {
        Key::new(
            "repo",
            &format!("{}/{}", self.host, self.path.to_ascii_lowercase()),
        )
    }
    pub fn link(&self, via: &'static str) -> Link {
        let site = if self.host == "github.com" {
            "GitHub"
        } else {
            "GitLab"
        };
        Link::new(site, self.url(), via).kind("source")
    }
}

/// The one item of `items` (raw `wbgetentities` entities by Q-id) whose source code
/// repository (P1324, best rank) is `repo` ([`Repo::of_values`]): an item whose best-rank values
/// name another forge address as well is not this one's (an organization's, a project of several
/// repositories), and two items that name it are ambiguous (a fork, a monorepo's projects).
pub fn repo_item(items: &std::collections::BTreeMap<String, Value>, repo: &Repo) -> Option<String> {
    let own = repo.key();
    let mut matching = items.iter().filter(|(_, raw)| {
        Repo::of_values(super::wikidata::best_values(raw, "P1324")).is_some_and(|r| r.key() == own)
    });
    let (qid, _) = matching.next()?;
    matching.next().is_none().then(|| qid.clone())
}

/// One release of a package and the repository its provenance names, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub package: Package,
    pub version: String,
    pub repository: Option<Repo>,
}
impl Release {
    /// Keys and links for the package card: the package's own key, and its repository as a
    /// link only. Several packages come from one repository (a workspace, a monorepo), so the
    /// repository is never a key that would join them.
    pub fn found(&self) -> Found {
        let mut found = Found::default();
        found.push_key(self.package.key());
        for link in self.package.links() {
            found.push_link(link);
        }
        if let Some(repo) = &self.repository {
            found.push_link(repo.link(match self.package.registry {
                Registry::Crates => "crates",
                Registry::Npm => "npm",
                Registry::PyPI => "pypi",
            }));
        }
        found
    }
}

fn version(v: &str) -> bool {
    plain(v, 100, |c| c.is_ascii_alphanumeric() || "-.+_!".contains(c))
}
/// A version as a page names it: it starts with a digit (`0.8.5`, `7.8.5`, `2.2.0`), never a
/// child path's word (`files`, `reviews`).
fn version_number(v: &str) -> bool {
    v.starts_with(|c: char| c.is_ascii_digit()) && version(v)
}

/// The crate and its default version (with its trusted-publishing record).
pub fn crates_request(package: &Package) -> Option<Request> {
    (package.registry == Registry::Crates).then_some(())?;
    Request::get(&format!(
        "https://crates.io/api/v1/crates/{}?include=default_version",
        package.name
    ))
}

/// The crate's default version, with the repository crates.io's trusted publishing recorded
/// for it.
pub fn parse_crates(status: u16, raw: &[u8], package: &Package) -> Result<Option<Release>> {
    let Some(raw) = body(status, raw, &[404])? else {
        return Ok(None);
    };
    let response: Value = serde_json::from_slice(raw)?;
    let krate = &response["crate"];
    let name = krate["name"].as_str().context("no crate name")?;
    let found = Package::new(Registry::Crates, name).context("invalid crate name")?;
    anyhow::ensure!(
        found.key() == package.key(),
        "crates.io answered for another crate"
    );
    let default = krate["default_version"].as_str().filter(|v| version(v));
    let Some(default) = default else {
        return Ok(None);
    };
    let record = response["versions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|v| v["num"] == default && v["crate"] == name);
    let repository = record.and_then(|v| {
        let t = &v["trustpub_data"];
        Repo::new(t["provider"].as_str()?, t["repository"].as_str()?)
    });
    Ok(Some(Release {
        package: found,
        version: default.to_owned(),
        repository,
    }))
}

/// The latest npm release.
pub fn npm_latest_request(package: &Package) -> Option<Request> {
    (package.registry == Registry::Npm).then_some(())?;
    Request::get(&format!(
        "https://registry.npmjs.org/{}/latest",
        package.name
    ))
}

/// The latest npm release, and the address of its attestations when it has provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NpmLatest {
    pub version: String,
    pub attestations: Option<Request>,
}

pub fn parse_npm_latest(status: u16, raw: &[u8], package: &Package) -> Result<Option<NpmLatest>> {
    let Some(raw) = body(status, raw, &[404])? else {
        return Ok(None);
    };
    let latest: Value = serde_json::from_slice(raw)?;
    anyhow::ensure!(
        latest["name"] == package.name.as_str(),
        "npm answered for another package"
    );
    let version = latest["version"]
        .as_str()
        .filter(|v| version(v))
        .context("no version")?;
    let attestations = latest["dist"]["attestations"]
        .as_object()
        .filter(|a| {
            a.get("provenance")
                .is_some_and(|p| p["predicateType"] == SLSA_V1)
        })
        .and_then(|a| a.get("url")?.as_str())
        .filter(|u| u.starts_with("https://registry.npmjs.org/-/npm/v1/attestations/"))
        .and_then(Request::get);
    Ok(Some(NpmLatest {
        version: version.to_owned(),
        attestations,
    }))
}

const SLSA_V1: &str = "https://slsa.dev/provenance/v1";

/// The repository npm's SLSA provenance names for this release. The subject must be this
/// package and version.
pub fn parse_npm_attestations(
    status: u16,
    raw: &[u8],
    package: &Package,
    version: &str,
) -> Result<Option<Repo>> {
    let Some(raw) = body(status, raw, &[404])? else {
        return Ok(None);
    };
    let response: Value = serde_json::from_slice(raw)?;
    let purl = format!("pkg:npm/{}@{version}", package.name.replacen('@', "%40", 1));
    let mut repos = Vec::new();
    for attestation in response["attestations"].as_array().into_iter().flatten() {
        if attestation["predicateType"] != SLSA_V1 {
            continue;
        }
        let envelope = &attestation["bundle"]["dsseEnvelope"];
        if envelope["payloadType"] != "application/vnd.in-toto+json" {
            continue;
        }
        let payload = base64::engine::general_purpose::STANDARD
            .decode(envelope["payload"].as_str().unwrap_or_default())?;
        let statement: Value = serde_json::from_slice(&payload)?;
        let subject_ok = statement["subject"]
            .as_array()
            .is_some_and(|s| s.iter().any(|s| s["name"] == purl.as_str()));
        if !subject_ok || statement["predicateType"] != SLSA_V1 {
            continue;
        }
        let workflow = &statement["predicate"]["buildDefinition"]["externalParameters"]["workflow"];
        if let Some(repo) = workflow["repository"].as_str().and_then(Repo::from_url) {
            repos.push(repo);
        }
    }
    repos.dedup();
    Ok(match repos.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    })
}

/// The latest PyPI release and its files.
pub fn pypi_request(package: &Package) -> Option<Request> {
    (package.registry == Registry::PyPI).then_some(())?;
    Request::get(&format!("https://pypi.org/pypi/{}/json", package.name))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PypiLatest {
    pub package: Package,
    pub version: String,
    /// The release's files, wheels first.
    pub files: Vec<String>,
}

pub fn parse_pypi(status: u16, raw: &[u8], package: &Package) -> Result<Option<PypiLatest>> {
    let Some(raw) = body(status, raw, &[404])? else {
        return Ok(None);
    };
    let response: Value = serde_json::from_slice(raw)?;
    let info = &response["info"];
    let name = info["name"].as_str().context("no name")?;
    let found = Package::new(Registry::PyPI, name).context("invalid name")?;
    anyhow::ensure!(
        found.key() == package.key(),
        "PyPI answered for another project"
    );
    let version = info["version"]
        .as_str()
        .filter(|v| version(v))
        .context("no version")?;
    let mut files: Vec<(bool, String)> = response["urls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| {
            let file = u["filename"].as_str()?;
            plain(file, 255, |c| {
                c.is_ascii_alphanumeric() || "-._+!".contains(c)
            })
            .then(|| (u["packagetype"] != "bdist_wheel", file.to_owned()))
        })
        .collect();
    files.sort();
    Ok(Some(PypiLatest {
        package: found,
        version: version.to_owned(),
        files: files.into_iter().map(|(_, f)| f).collect(),
    }))
}

/// The PEP 740 provenance of one file of a release.
pub fn pypi_provenance_request(latest: &PypiLatest, file: &str) -> Option<Request> {
    let mut r = Request::get(&format!(
        "https://pypi.org/integrity/{}/{}/{}/provenance",
        latest.package.name,
        encode(&latest.version),
        encode(file)
    ))?;
    r.accept = Some("application/vnd.pypi.integrity.v1+json");
    Some(r)
}

/// The repository the file's trusted publisher names, when every attestation agrees.
pub fn parse_pypi_provenance(status: u16, raw: &[u8]) -> Result<Option<Repo>> {
    let Some(raw) = body(status, raw, &[404])? else {
        return Ok(None);
    };
    let response: Value = serde_json::from_slice(raw)?;
    let mut repos: Vec<Option<Repo>> = response["attestation_bundles"]
        .as_array()
        .context("no attestation bundles")?
        .iter()
        .map(|b| {
            let p = &b["publisher"];
            Repo::new(p["kind"].as_str()?, p["repository"].as_str()?)
        })
        .collect();
    repos.dedup();
    Ok(match repos.as_slice() {
        [Some(one)] => Some(one.clone()),
        _ => None,
    })
}

/// deps.dev's record of one release.
pub fn depsdev_request(package: &Package, version: &str) -> Option<Request> {
    Request::get(&format!(
        "https://api.deps.dev/v3/systems/{}/packages/{}/versions/{}",
        depsdev_system(package.registry),
        encode(&package.name),
        encode(version)
    ))
}
fn depsdev_system(registry: Registry) -> &'static str {
    match registry {
        Registry::Crates => "cargo",
        Registry::Npm => "npm",
        Registry::PyPI => "pypi",
    }
}

/// The source repository deps.dev links through a verified SLSA attestation, when there is
/// exactly one, from its answer for exactly this package and version.
pub fn parse_depsdev(
    status: u16,
    raw: &[u8],
    package: &Package,
    version: &str,
) -> Result<Option<Repo>> {
    let Some(raw) = body(status, raw, &[404])? else {
        return Ok(None);
    };
    let response: Value = serde_json::from_slice(raw)?;
    let answered = &response["versionKey"];
    let same = answered["system"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case(depsdev_system(package.registry)))
        && answered["name"].as_str().is_some_and(|name| {
            Package {
                registry: package.registry,
                name: name.to_owned(),
            }
            .key()
                == package.key()
        })
        && answered["version"] == version;
    anyhow::ensure!(same, "deps.dev answered for another package or version");
    let mut repos: Vec<Repo> = response["relatedProjects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| {
            p["relationProvenance"] == "SLSA_ATTESTATION" && p["relationType"] == "SOURCE_REPO"
        })
        .filter_map(|p| {
            let (host, path) = p["projectKey"]["id"].as_str()?.split_once('/')?;
            Repo::new(host, path)
        })
        .collect();
    repos.dedup();
    Ok(match repos.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    })
}

/// The repository the provenance of a release's files names, when they agree: files that name
/// two repositories name none.
pub fn one_repository(mut named: Vec<Repo>) -> Option<Repo> {
    named.sort_by_key(Repo::key);
    named.dedup();
    match named.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    }
}

/// Whether Software Heritage archives a repository.
pub fn software_heritage_request(repo: &Repo) -> Option<Request> {
    Request::get(&format!(
        "https://archive.softwareheritage.org/api/1/origin/{}/get/",
        repo.url()
    ))
}

/// Software Heritage's browse page for the repository, when it is archived.
pub fn parse_software_heritage(status: u16, raw: &[u8], repo: &Repo) -> Result<Option<Link>> {
    let Some(raw) = body(status, raw, &[404])? else {
        return Ok(None);
    };
    let origin: Value = serde_json::from_slice(raw)?;
    Ok((origin["url"] == repo.url().as_str()).then(|| {
        Link::new(
            "Software Heritage",
            format!(
                "https://archive.softwareheritage.org/browse/origin/?origin_url={}",
                encode(&repo.url())
            ),
            "softwareheritage",
        )
    }))
}

/// This family in the lookups' table ([`super::FAMILIES`]).
pub struct Lookups;
impl super::Family for Lookups {
    #[cfg(any(test, feature = "test-util"))]
    fn name(&self) -> &'static str {
        "packages"
    }
    fn sources(&self) -> Vec<std::sync::Arc<dyn crate::also_on::Source>> {
        vec![
            std::sync::Arc::new(also_on::Packages(
                crate::lookups::packages::Registry::Crates,
            )),
            std::sync::Arc::new(also_on::Packages(crate::lookups::packages::Registry::Npm)),
            std::sync::Arc::new(also_on::Packages(crate::lookups::packages::Registry::PyPI)),
            std::sync::Arc::new(also_on::SoftwareHeritage),
        ]
    }
}

/// The forms of key the packages sources record (`also_on::Source::key_forms`).
pub const KEY_FORMS: &[(&str, &str)] = &[
    ("crate", "serde-json"),
    ("npm", "left-pad"),
    ("pypi", "requests"),
    ("repo", "github.com/pubky/pinakes"),
    ("wikidata", "Q42"),
];
/// The also-on sources that run these lookups: each fetches through the egress (its policy,
/// budgets and shared discovery cache), hands the answer to this module's parsers, and reports
/// keys and derived links.
pub mod also_on {
    use crate::{
        also_on::{self, Context, Source, Subject},
        lookups::{secondary, send, with_retry},
    };
    use anyhow::Result;
    use async_trait::async_trait;

    /// A package on crates.io, npm or PyPI: its pages on the registry and documentation sites, its
    /// name as key, and its source repository only when signed build provenance names it.
    pub struct Packages(pub crate::lookups::packages::Registry);

    impl Packages {
        fn package(&self, subject: &Subject) -> Option<crate::lookups::packages::Package> {
            crate::lookups::packages::Package::from_uri(&subject.uri)
                .filter(|p| p.registry == self.0)
        }
        /// deps.dev's `SLSA_ATTESTATION` source repository, when the registry's own record names
        /// none.
        async fn depsdev(
            cx: &Context,
            package: &crate::lookups::packages::Package,
            version: &str,
        ) -> Result<Option<crate::lookups::packages::Repo>> {
            let Some(request) = crate::lookups::packages::depsdev_request(package, version) else {
                return Ok(None);
            };
            let f = send(cx, &request, "depsdev_busy").await?;
            crate::lookups::packages::parse_depsdev(f.status, &f.body, package, version)
        }
    }

    #[async_trait]
    impl Source for Packages {
        fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
            crate::lookups::packages::KEY_FORMS
        }
        fn budgets(&self) -> &'static [(&'static str, f64)] {
            match self.0 {
                // crates.io: 1 request/s.
                crate::lookups::packages::Registry::Crates => &[("crates.io", 1.0)],
                _ => &[],
            }
        }
        fn single_namespaces(&self) -> &'static [&'static str] {
            match self.0 {
                crate::lookups::packages::Registry::Crates => &["crate"],
                crate::lookups::packages::Registry::Npm => &["npm"],
                crate::lookups::packages::Registry::PyPI => &["pypi"],
            }
        }
        fn search_key(&self, namespace: &str, value: &str) -> Option<String> {
            use crate::lookups::packages::{Package, Registry};
            let registry = match (namespace, self.0) {
                ("crate", Registry::Crates) | ("npm", Registry::Npm) | ("pypi", Registry::PyPI) => {
                    self.0
                }
                _ => return None,
            };
            Some(Package::new(registry, value)?.key().to_string())
        }
        /// A package's own page only (or its page at one version), never a page under it.
        fn service_name(&self, host: &str, url: &url::Url) -> Option<&'static str> {
            use crate::lookups::packages::{Package, Registry};
            let name = match (self.0, host) {
                (Registry::Crates, "crates.io") => "crates.io",
                (Registry::Crates, "docs.rs") => "Docs.rs",
                (Registry::Crates, "lib.rs") => "lib.rs",
                (Registry::Npm, "npmjs.com") => "npm",
                (Registry::Npm, "jsdelivr.com") => "jsDelivr",
                (Registry::Npm, "unpkg.com") => "unpkg",
                (Registry::PyPI, "pypi.org") => "PyPI",
                _ => return None,
            };
            let object = if host == "unpkg.com" {
                // unpkg's page for a package: `/{name}/` or `/@scope/{name}/`, nothing under it.
                let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
                match segments.as_slice() {
                    [scope, name] => {
                        scope.starts_with('@')
                            && Package::new(Registry::Npm, &format!("{scope}/{name}")).is_some()
                    }
                    [name] => !name.starts_with('@') && Package::new(Registry::Npm, name).is_some(),
                    _ => false,
                }
            } else {
                Package::from_uri(url.as_str()).is_some()
            };
            object.then_some(name)
        }
        fn id(&self) -> &'static str {
            match self.0 {
                crate::lookups::packages::Registry::Crates => "crates",
                crate::lookups::packages::Registry::Npm => "npm",
                crate::lookups::packages::Registry::PyPI => "pypi",
            }
        }
        fn applies(&self, subject: &Subject) -> bool {
            self.package(subject).is_some()
        }
        async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<also_on::Found> {
            use crate::lookups::packages::{self as p, Registry};
            let Some(package) = self.package(subject) else {
                return Ok(also_on::Found::default());
            };
            // The registry's own answer is the package (its existence and version); the provenance
            // reads and deps.dev only add the repository, so their failure costs that alone.
            let mut retry = None;
            let release = match self.0 {
                Registry::Crates => {
                    let Some(request) = p::crates_request(&package) else {
                        return Ok(also_on::Found::default());
                    };
                    let f = send(cx, &request, "crates_busy").await?;
                    p::parse_crates(f.status, &f.body, &package)?
                }
                Registry::Npm => {
                    let Some(request) = p::npm_latest_request(&package) else {
                        return Ok(also_on::Found::default());
                    };
                    let f = send(cx, &request, "npm_busy").await?;
                    match p::parse_npm_latest(f.status, &f.body, &package)? {
                        None => None,
                        Some(latest) => {
                            let repository = match &latest.attestations {
                                Some(request) => secondary(
                                    "npm",
                                    &mut retry,
                                    async {
                                        let f = send(cx, request, "npm_busy").await?;
                                        p::parse_npm_attestations(
                                            f.status,
                                            &f.body,
                                            &package,
                                            &latest.version,
                                        )
                                    }
                                    .await,
                                )
                                .flatten(),
                                None => None,
                            };
                            Some(p::Release {
                                package: package.clone(),
                                version: latest.version,
                                repository,
                            })
                        }
                    }
                }
                Registry::PyPI => {
                    let Some(request) = p::pypi_request(&package) else {
                        return Ok(also_on::Found::default());
                    };
                    let f = send(cx, &request, "pypi_busy").await?;
                    match p::parse_pypi(f.status, &f.body, &package)? {
                        None => None,
                        Some(latest) => {
                            // The files' provenance names the publisher; files that name two
                            // repositories name none.
                            let mut named = vec![];
                            for file in latest.files.iter().take(2) {
                                let Some(request) = p::pypi_provenance_request(&latest, file)
                                else {
                                    continue;
                                };
                                let read = secondary(
                                    "pypi",
                                    &mut retry,
                                    async {
                                        let f = send(cx, &request, "pypi_busy").await?;
                                        p::parse_pypi_provenance(f.status, &f.body)
                                    }
                                    .await,
                                );
                                named.extend(read.flatten());
                            }
                            let repository = p::one_repository(named);
                            Some(p::Release {
                                package: latest.package.clone(),
                                version: latest.version,
                                repository,
                            })
                        }
                    }
                }
            };
            let Some(mut release) = release else {
                return Ok(also_on::Found::default());
            };
            if release.repository.is_none() {
                let named = Self::depsdev(cx, &release.package, &release.version).await;
                release.repository = secondary("depsdev", &mut retry, named).flatten();
            }
            Ok(with_retry(release.found().into_also_on(self.id()), retry))
        }
    }

    /// A repository on GitHub or GitLab that Software Heritage archives: its archive page; and
    /// the Wikidata item whose source code repository it is ([`repo_wikidata`]).
    pub struct SoftwareHeritage;

    /// The Wikidata item whose source code repository (P1324) is `repo`
    /// (`packages::repo_item`): one search for the ways editors write its address
    /// (`Repo::spellings`), the items it proposes read back in one request and their claims
    /// compared. `None` when no item or several are the repository's, when more items than one
    /// search returns carry it, or when the items' read is over its cap.
    async fn repo_wikidata(
        cx: &Context,
        repo: &crate::lookups::packages::Repo,
    ) -> Result<Option<crate::hubs::wikidata::Item>> {
        use crate::hubs::wikidata;
        let Some(mut hits) = wikidata::search_any(&cx.egress, "P1324", &repo.spellings()).await?
        else {
            return Ok(None);
        };
        hits.sort();
        hits.dedup();
        if hits.is_empty() {
            return Ok(None);
        }
        // The proposed items in one read; over its cap together, each alone (as `item_with` reads
        // them). An item over the cap alone can't be compared, so the search has no answer.
        let answers = match wikidata::entities_answer(&cx.egress, &hits).await {
            Err(error) if hits.len() > 1 && crate::resolver::egress::over_cap(&error) => {
                let mut answers = vec![];
                for qid in &hits {
                    match wikidata::entities_answer(&cx.egress, std::slice::from_ref(qid)).await {
                        Err(error) if crate::resolver::egress::over_cap(&error) => return Ok(None),
                        answer => answers.extend(answer?),
                    }
                }
                answers
            }
            Err(error) if crate::resolver::egress::over_cap(&error) => return Ok(None),
            answer => answer?.into_iter().collect(),
        };
        let mut hubs = vec![];
        let mut raw = std::collections::BTreeMap::new();
        for answer in answers {
            hubs.extend(wikidata::parse_entities(&answer));
            raw.extend(crate::lookups::wikidata::entities(answer)?);
        }
        let Some(qid) = crate::lookups::packages::repo_item(&raw, repo) else {
            return Ok(None);
        };
        Ok(hubs.into_iter().find(|i| i.qid == qid))
    }

    #[async_trait]
    impl Source for SoftwareHeritage {
        fn key_forms(&self) -> &'static [(&'static str, &'static str)] {
            crate::lookups::packages::KEY_FORMS
        }
        fn budgets(&self) -> &'static [(&'static str, f64)] {
            // Software Heritage: 120 requests/hour anonymous.
            &[("archive.softwareheritage.org", 120.0 / 3600.0)]
        }
        fn single_namespaces(&self) -> &'static [&'static str] {
            &["repo"]
        }
        fn search_key(&self, namespace: &str, value: &str) -> Option<String> {
            let (host, path) = value.split_once('/').filter(|_| namespace == "repo")?;
            Some(
                crate::lookups::packages::Repo::new(host, path)?
                    .key()
                    .to_string(),
            )
        }
        /// A repository's own page (`Repo::from_url`), or an origin's archive page
        /// (`/browse/origin/?origin_url=…`).
        fn service_name(&self, host: &str, url: &url::Url) -> Option<&'static str> {
            let (name, object) = match host {
                "github.com" | "gitlab.com" => (
                    if host == "github.com" {
                        "GitHub"
                    } else {
                        "GitLab"
                    },
                    crate::lookups::packages::Repo::from_url(url.as_str()).is_some(),
                ),
                "archive.softwareheritage.org" => (
                    "Software Heritage",
                    url.path_segments()?
                        .filter(|s| !s.is_empty())
                        .eq(["browse", "origin"])
                        && url.query_pairs().any(|(k, _)| k == "origin_url"),
                ),
                _ => return None,
            };
            object.then_some(name)
        }
        fn id(&self) -> &'static str {
            "software_heritage"
        }
        fn applies(&self, subject: &Subject) -> bool {
            crate::lookups::packages::Repo::from_url(&subject.uri).is_some()
        }
        async fn lookup(&self, cx: &Context, subject: &Subject) -> Result<also_on::Found> {
            let Some(repo) = crate::lookups::packages::Repo::from_url(&subject.uri) else {
                return Ok(also_on::Found::default());
            };
            let Some(request) = crate::lookups::packages::software_heritage_request(&repo) else {
                return Ok(also_on::Found::default());
            };
            // The repository's key is its own; the archive page is Software Heritage's to answer.
            let mut retry = None;
            let archived = secondary(
                "software_heritage",
                &mut retry,
                async {
                    let f = send(cx, &request, "software_heritage_busy").await?;
                    crate::lookups::packages::parse_software_heritage(f.status, &f.body, &repo)
                }
                .await,
            );
            let item = secondary("wikidata", &mut retry, repo_wikidata(cx, &repo).await).flatten();
            let mut found = crate::lookups::Found {
                keys: vec![repo.key()],
                links: archived.flatten().into_iter().collect(),
            }
            .into_also_on("software_heritage");
            // The item's Q-id is an exact key (its statement names this repository), with its
            // Wikidata page, official website and encyclopedia entries.
            // The page and website as a Wikipedia article's item gives them (`item_pages`).
            if let Some(hub) = item {
                if let Some(key) = crate::hubs::key::wikidata(&hub.qid) {
                    found.keys.push(also_on::Key {
                        key,
                        via: "wikidata".into(),
                    });
                }
                found.links.extend(crate::wikipedia::item_pages(&hub));
                found.links.extend(crate::wikipedia::encyclopedias(&hub));
                found.links.extend(crate::wikipedia::editions(&hub, None));
            }
            Ok(with_retry(found, retry))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::lookups::fixture::{at, keys, recorded, sites};

        #[tokio::test(start_paused = true)]
        async fn packages() {
            use crate::lookups::packages::Registry;
            let cx = recorded(vec![]);
            let crates = Packages(Registry::Crates);
            let rand = at("https://crates.io/crates/rand");
            assert!(crates.applies(&rand) && !Packages(Registry::Npm).applies(&rand));
            let found = crates.lookup(&cx, &rand).await.unwrap();
            assert!(keys(&found).contains(&"crate:rand"), "{:?}", keys(&found));
            assert!(sites(&found).contains(&"Docs.rs https://docs.rs/rand".to_owned()));
            // rand's provenance (trusted publishing, or deps.dev's SLSA attestation) names its
            // repository: a link, never a key (rand_core and rand_chacha come from it too).
            assert_eq!(keys(&found), ["crate:rand"]);
            assert!(
                sites(&found).contains(&"GitHub https://github.com/rust-random/rand".to_owned()),
                "{:?}",
                sites(&found)
            );
            assert!(found.links.iter().all(|l| l.via == "crates"));

            let semver = Packages(Registry::Npm)
                .lookup(&cx, &at("https://www.npmjs.com/package/semver"))
                .await
                .unwrap();
            assert_eq!(keys(&semver), ["npm:semver"]);
            assert!(
                sites(&semver).contains(&"GitHub https://github.com/npm/node-semver".to_owned()),
                "{:?}",
                sites(&semver)
            );
            // left-pad publishes no provenance: no repository.
            let left_pad = Packages(Registry::Npm)
                .lookup(&cx, &at("https://www.npmjs.com/package/left-pad"))
                .await
                .unwrap();
            assert_eq!(keys(&left_pad), ["npm:left-pad"]);

            let urllib3 = Packages(Registry::PyPI)
                .lookup(&cx, &at("https://pypi.org/project/urllib3/"))
                .await
                .unwrap();
            assert_eq!(keys(&urllib3), ["pypi:urllib3"]);
            assert!(
                sites(&urllib3).contains(&"GitHub https://github.com/urllib3/urllib3".to_owned()),
                "{:?}",
                sites(&urllib3)
            );

            // The repository itself, on Software Heritage (120 requests an hour: one every 30 s).
            let repo = at("https://github.com/rust-random/rand");
            assert!(SoftwareHeritage.applies(&repo));
            let archived = SoftwareHeritage.lookup(&cx, &repo).await.unwrap();
            // Its Wikidata item names it as its one source code repository (P1324): the item's
            // Q-id is a key, its page and official website are links.
            assert_eq!(
                keys(&archived),
                ["repo:github.com/rust-random/rand", "wikidata:Q111101657"]
            );
            assert_eq!(
                sites(&archived)[1..],
                [
                    "Wikidata https://www.wikidata.org/wiki/Q111101657",
                    "Official website https://rust-random.github.io/book"
                ]
            );
            assert!(sites(&archived)[0].starts_with("Software Heritage "));
            tokio::time::advance(std::time::Duration::from_secs(31)).await;
            let missing = SoftwareHeritage
                .lookup(&cx, &at("https://github.com/pubky/pinakes-no-such-repo"))
                .await
                .unwrap();
            assert!(missing.links.is_empty());
        }

        /// A repository's Wikidata item: the one item whose source code repository (P1324) is
        /// the repository, found by one search for every way editors write its address. ripgrep's
        /// item writes it with `.git` (and a `git://` copy, no forge page); react/react is named by
        /// more items than one search returns, and a repository no item names has none.
        #[tokio::test(start_paused = true)]
        async fn a_repository_takes_the_one_item_naming_it_its_source_code() {
            let cx = recorded(vec![]);
            let ripgrep = SoftwareHeritage
                .lookup(&cx, &at("https://github.com/BurntSushi/ripgrep"))
                .await
                .unwrap();
            assert_eq!(
                keys(&ripgrep),
                ["repo:github.com/burntsushi/ripgrep", "wikidata:Q91665055"]
            );
            assert_eq!(ripgrep.retry_after, None);
            let links = sites(&ripgrep);
            assert!(
                links.contains(&"Wikidata https://www.wikidata.org/wiki/Q91665055".to_owned())
                    && links.contains(
                        &"Official website https://github.com/BurntSushi/ripgrep".to_owned()
                    )
                    && links.iter().any(|l| l.starts_with("Wikipedia (cs) ")),
                "{links:?}"
            );
            for (uri, own) in [
                (
                    "https://github.com/react/react",
                    "repo:github.com/react/react",
                ),
                (
                    "https://github.com/pubky/pinakes-no-such-repo",
                    "repo:github.com/pubky/pinakes-no-such-repo",
                ),
            ] {
                let found = SoftwareHeritage.lookup(&cx, &at(uri)).await.unwrap();
                assert_eq!(keys(&found), [own], "{uri}");
                // Wikidata answered (no retry): the search's own answer gave no item.
                assert_eq!(found.retry_after, None, "{uri}");
                assert!(
                    !sites(&found).iter().any(|s| s.contains("wikidata.org")),
                    "{uri}"
                );
            }
        }

        /// No link or ID check of this family slices a string inside a multibyte character, and no
        /// parser panics on an answer it doesn't expect.
        #[test]
        fn spellings_and_answers_never_panic() {
            use crate::lookups::{fixture, packages};
            for s in fixture::multibyte_spellings(&[
                "https://crates.io/crates/serde_json",
                "https://docs.rs/crate/rand/0.10.3",
                "https://www.npmjs.com/package/@sigstore/sign",
                "https://www.jsdelivr.com/package/npm/vite",
                "https://pypi.org/project/urllib3/",
                "https://github.com/npm/node-semver.git",
            ]) {
                packages::Package::from_uri(&s);
                packages::Repo::from_url(&s);
            }
            let pkg = |registry, name: &str| packages::Package {
                registry,
                name: name.to_owned(),
            };
            let repo = packages::Repo::new("github.com", "a/b").unwrap();
            for (status, raw) in fixture::malformed_answers() {
                let _ = packages::parse_crates(status, raw, &pkg(packages::Registry::Crates, "a"));
                let _ = packages::parse_npm_latest(status, raw, &pkg(packages::Registry::Npm, "a"));
                let _ = packages::parse_npm_attestations(
                    status,
                    raw,
                    &pkg(packages::Registry::Npm, "a"),
                    "1.0.0",
                );
                let _ = packages::parse_pypi(status, raw, &pkg(packages::Registry::PyPI, "a"));
                let _ = packages::parse_pypi_provenance(status, raw);
                let _ = packages::parse_depsdev(
                    status,
                    raw,
                    &pkg(packages::Registry::Npm, "a"),
                    "1.0.0",
                );
                let _ = packages::parse_software_heritage(status, raw, &repo);
            }
        }

        /// Its key namespaces and services, as searches and cards name them.
        #[test]
        fn keys_and_service_names() {
            use crate::lookups::{search_key, service_name};
            for (namespace, value, key) in [
                ("crate", "Serde_JSON", "crate:serde-json"),
                ("npm", "@sigstore/sign", "npm:@sigstore/sign"),
                ("pypi", "Zope.Interface", "pypi:zope-interface"),
                (
                    "repo",
                    "github.com/Rust-Random/rand",
                    "repo:github.com/rust-random/rand",
                ),
            ] {
                assert_eq!(
                    search_key(namespace, value).as_deref(),
                    Some(key),
                    "{namespace}:{value}"
                );
            }
            assert_eq!(search_key("repo", "example.org/a/b"), None);
            assert_eq!(
                service_name("https://crates.io/crates/rand"),
                Some("crates.io")
            );
            assert_eq!(
                service_name("https://github.com/rust-random/rand"),
                Some("GitHub")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lookups::fixture;

    /// Only an object's own page on this family's services is named after the service; any
    /// other page there (a topic list, a search, a user's page, a page under an object) is not.
    #[test]
    fn only_an_objects_own_page_is_named_after_its_service() {
        for (uri, name) in [
            ("https://docs.rs/rand/latest/rand/", Some("Docs.rs")),
            ("https://lib.rs/crates/rand", Some("lib.rs")),
            ("https://www.npmjs.com/package/@sigstore/sign", Some("npm")),
            ("https://www.jsdelivr.com/package/npm/vite", Some("jsDelivr")),
            ("https://unpkg.com/@sigstore/sign/", Some("unpkg")),
            ("https://unpkg.com/semver/", Some("unpkg")),
            ("https://pypi.org/project/urllib3/", Some("PyPI")),
            ("https://gitlab.com/inkscape/inkscape", Some("GitLab")),
            (
                "https://github.com/rust-random/rand?tab=readme-ov-file",
                Some("GitHub"),
            ),
            (
                "https://github.com/rust-random/rand?utm_source=x&ref=producthunt#readme",
                Some("GitHub"),
            ),
            ("https://gitlab.com/inkscape/inkscape?tab=readme", Some("GitLab")),
            (
                "https://archive.softwareheritage.org/browse/origin/?origin_url=https://github.com/rust-random/rand",
                Some("Software Heritage"),
            ),
            ("https://github.com/topics/rust", None),
            ("https://github.com/orgs/rust-lang", None),
            ("https://github.com/rust-random/rand/issues/1", None),
            ("https://gitlab.com/inkscape/inkscape/-/issues", None),
            ("https://github.com/rust-random/rand?q=gen", None),
            ("https://github.com/search?q=rand&type=repositories", None),
            ("https://github.com/topics/rust?tab=readme-ov-file", None),
            ("https://gitlab.com/explore/projects", None),
            ("https://gitlab.com/explore/projects/starred", None),
            ("https://gitlab.com/groups/inkscape", None),
            ("https://gitlab.com/search?search=inkscape", None),
            ("https://www.npmjs.com/search?q=semver", None),
            ("https://www.npmjs.com/package/semver/access", None),
            ("https://www.npmjs.com/~isaacs", None),
            ("https://unpkg.com/semver/package.json", None),
            ("https://crates.io/categories/science", None),
            ("https://docs.rs/rand/latest/rand/fn.random.html", None),
            ("https://pypi.org/user/urllib3/", None),
            ("https://archive.softwareheritage.org/", None),
        ] {
            assert_eq!(crate::lookups::service_name(uri), name, "{uri}");
        }
    }

    /// Every link this family derives is named, by its URL, as the link names its service: the
    /// object-page rule never unnames the family's own links.
    #[test]
    fn every_derived_link_is_named_as_its_service() {
        let release = Release {
            package: Package::new(Registry::Npm, "@sigstore/sign").unwrap(),
            version: "1.0.0".into(),
            repository: Repo::from_url("https://github.com/sigstore/sigstore-js"),
        };
        let crate_release = Release {
            package: Package::new(Registry::Crates, "rand").unwrap(),
            version: "0.8.5".into(),
            repository: Repo::from_url("https://gitlab.com/inkscape/inkscape"),
        };
        let pypi = Release {
            package: Package::new(Registry::PyPI, "urllib3").unwrap(),
            version: "2.2.0".into(),
            repository: None,
        };
        let links: Vec<_> = [release, crate_release, pypi]
            .iter()
            .flat_map(|r| r.found().links)
            .collect();
        assert!(!links.is_empty());
        for link in &links {
            assert_eq!(
                crate::lookups::service_name(&link.uri),
                Some(link.site.as_str()),
                "{}",
                link.uri
            );
        }
    }

    fn pkg(registry: Registry, name: &str) -> Package {
        Package::new(registry, name).unwrap()
    }

    #[test]
    fn names_from_uris() {
        for (uri, registry, name) in [
            (
                "https://crates.io/crates/serde_json",
                Registry::Crates,
                "serde_json",
            ),
            (
                "https://docs.rs/rand/latest/rand/",
                Registry::Crates,
                "rand",
            ),
            (
                "https://docs.rs/crate/rand/0.10.3",
                Registry::Crates,
                "rand",
            ),
            ("https://lib.rs/crates/tokio", Registry::Crates, "tokio"),
            (
                "https://www.npmjs.com/package/semver",
                Registry::Npm,
                "semver",
            ),
            (
                "https://www.npmjs.com/package/@sigstore/sign",
                Registry::Npm,
                "@sigstore/sign",
            ),
            (
                "https://www.jsdelivr.com/package/npm/vite",
                Registry::Npm,
                "vite",
            ),
            (
                "https://pypi.org/project/urllib3/",
                Registry::PyPI,
                "urllib3",
            ),
        ] {
            assert_eq!(Package::from_uri(uri), Some(pkg(registry, name)), "{uri}");
        }
        for uri in [
            "https://docs.rs/about",
            "https://crates.io/search?q=x",
            "https://www.npmjs.com/package/",
            "https://www.npmjs.com/package/@scope",
            "https://pypi.org/project/-bad-/",
            "https://example.com/crates/rand",
        ] {
            assert_eq!(Package::from_uri(uri), None, "{uri}");
        }
    }

    #[test]
    fn keys() {
        assert_eq!(
            pkg(Registry::Crates, "Serde_JSON").key().as_str(),
            "crate:serde-json"
        );
        assert_eq!(
            pkg(Registry::PyPI, "Zope.Interface__x").key().as_str(),
            "pypi:zope-interface-x"
        );
        assert_eq!(
            pkg(Registry::Npm, "@sigstore/sign").key().as_str(),
            "npm:@sigstore/sign"
        );
        let repo = Repo::from_url("https://github.com/NPM/node-semver.git").unwrap();
        assert_eq!(repo.url(), "https://github.com/NPM/node-semver");
        assert_eq!(repo.key().as_str(), "repo:github.com/npm/node-semver");
        for bad in [
            "https://github.com/npm",
            "https://github.com/a/b/c",
            "https://example.com/a/b",
            "http://github.com/a/b",
            "https://github.com/a/..",
        ] {
            assert_eq!(Repo::from_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn templates() {
        let links = pkg(Registry::Npm, "@sigstore/sign").links();
        assert_eq!(
            links.iter().map(|l| l.uri.as_str()).collect::<Vec<_>>(),
            [
                "https://www.npmjs.com/package/@sigstore/sign",
                "https://www.jsdelivr.com/package/npm/@sigstore/sign",
                "https://unpkg.com/@sigstore/sign/"
            ]
        );
        assert_eq!(
            pkg(Registry::Crates, "rand").links()[1].uri,
            "https://docs.rs/rand"
        );
    }

    #[test]
    fn crates_trusted_publishing() {
        let rand = pkg(Registry::Crates, "rand");
        assert_eq!(
            crates_request(&rand).unwrap().url.as_str(),
            "https://crates.io/api/v1/crates/rand?include=default_version"
        );
        assert!(crates_request(&pkg(Registry::Npm, "rand")).is_none());
        let release = parse_crates(200, &fixture::read("crates-rand.json"), &rand)
            .unwrap()
            .unwrap();
        assert_eq!(release.version, "0.10.3");
        let found = release.found();
        assert_eq!(
            found.keys.iter().map(Key::as_str).collect::<Vec<_>>(),
            ["crate:rand"]
        );
        let repo = found.links.last().unwrap();
        assert_eq!(
            (repo.site.as_str(), repo.uri.as_str(), repo.kind),
            (
                "GitHub",
                "https://github.com/rust-random/rand",
                Some("source")
            )
        );
        // serde declares a repository but has no trusted-publishing record: no join.
        let serde = pkg(Registry::Crates, "serde");
        let release = parse_crates(200, &fixture::read("crates-serde.json"), &serde)
            .unwrap()
            .unwrap();
        assert_eq!(release.repository, None);
        assert_eq!(release.found().keys, [serde.key()]);
        assert_eq!(parse_crates(404, b"{}", &serde).unwrap(), None);
    }

    #[test]
    fn npm_provenance() {
        let semver = pkg(Registry::Npm, "semver");
        assert_eq!(
            npm_latest_request(&semver).unwrap().url.as_str(),
            "https://registry.npmjs.org/semver/latest"
        );
        let latest = parse_npm_latest(200, &fixture::read("npm-semver-latest.json"), &semver)
            .unwrap()
            .unwrap();
        assert_eq!(latest.version, "7.8.5");
        assert_eq!(
            latest.attestations.as_ref().unwrap().url.as_str(),
            "https://registry.npmjs.org/-/npm/v1/attestations/semver@7.8.5"
        );
        let attestations = fixture::read("npm-semver-attestations.json");
        let repo = parse_npm_attestations(200, &attestations, &semver, "7.8.5")
            .unwrap()
            .unwrap();
        assert_eq!(repo.url(), "https://github.com/npm/node-semver");
        // The statement's subject must be this release.
        assert_eq!(
            parse_npm_attestations(200, &attestations, &semver, "7.8.4").unwrap(),
            None
        );
        let other = pkg(Registry::Npm, "semver2");
        assert_eq!(
            parse_npm_attestations(200, &attestations, &other, "7.8.5").unwrap(),
            None
        );

        let left_pad = pkg(Registry::Npm, "left-pad");
        let latest = parse_npm_latest(200, &fixture::read("npm-left-pad-latest.json"), &left_pad)
            .unwrap()
            .unwrap();
        assert_eq!(latest.attestations, None);
        assert!(
            parse_npm_latest(200, &fixture::read("npm-left-pad-latest.json"), &semver).is_err()
        );
    }

    #[test]
    fn pypi_trusted_publisher() {
        let urllib3 = pkg(Registry::PyPI, "urllib3");
        let latest = parse_pypi(200, &fixture::read("pypi-urllib3.json.gz"), &urllib3)
            .unwrap()
            .unwrap();
        assert_eq!(latest.version, "2.8.0");
        assert_eq!(
            latest.files,
            ["urllib3-2.8.0-py3-none-any.whl", "urllib3-2.8.0.tar.gz"]
        );
        let r = pypi_provenance_request(&latest, &latest.files[0]).unwrap();
        assert_eq!(
            r.url.as_str(),
            "https://pypi.org/integrity/urllib3/2.8.0/urllib3-2.8.0-py3-none-any.whl/provenance"
        );
        assert_eq!(r.accept, Some("application/vnd.pypi.integrity.v1+json"));
        let repo = parse_pypi_provenance(200, &fixture::read("pypi-urllib3-provenance.json"))
            .unwrap()
            .unwrap();
        assert_eq!(repo.url(), "https://github.com/urllib3/urllib3");
        assert_eq!(
            parse_pypi_provenance(404, &fixture::read("pypi-six-provenance.json")).unwrap(),
            None
        );
    }

    #[test]
    fn deps_dev() {
        let semver = pkg(Registry::Npm, "semver");
        assert_eq!(
            depsdev_request(&semver, "7.8.5").unwrap().url.as_str(),
            "https://api.deps.dev/v3/systems/npm/packages/semver/versions/7.8.5"
        );
        assert!(
            depsdev_request(&pkg(Registry::Npm, "@sigstore/sign"), "1.0.0")
                .unwrap()
                .url
                .as_str()
                .contains("/packages/%40sigstore%2Fsign/")
        );
        let semver = fixture::read("depsdev-npm-semver.json");
        let npm = pkg(Registry::Npm, "semver");
        let repo = parse_depsdev(200, &semver, &npm, "7.8.5").unwrap().unwrap();
        assert_eq!(repo.url(), "https://github.com/npm/node-semver");
        // Only the answer for the package and version asked counts.
        assert!(parse_depsdev(200, &semver, &npm, "7.8.4").is_err());
        assert!(parse_depsdev(200, &semver, &pkg(Registry::Npm, "semver2"), "7.8.5").is_err());
        assert!(parse_depsdev(200, &semver, &pkg(Registry::PyPI, "semver"), "7.8.5").is_err());
        // rand's repository is unverified metadata there.
        assert_eq!(
            parse_depsdev(
                200,
                &fixture::read("depsdev-cargo-rand.json"),
                &pkg(Registry::Crates, "rand"),
                "0.10.3"
            )
            .unwrap(),
            None
        );
    }

    /// A registry or documentation page is the package only at the package's own page, or its
    /// page at one version; a function, a source file, a dependency list or any other child
    /// path names no package.
    #[test]
    fn a_page_under_a_package_names_no_package() {
        let key = |uri: &str| Package::from_uri(uri).map(|p| p.key().as_str().to_owned());
        for (uri, want) in [
            ("https://crates.io/crates/rand", Some("crate:rand")),
            ("https://crates.io/crates/rand/0.8.5", Some("crate:rand")),
            ("https://crates.io/crates/rand/versions", None),
            ("https://crates.io/crates/rand/0.8.5/dependencies", None),
            ("https://lib.rs/crates/rand", Some("crate:rand")),
            ("https://lib.rs/crates/rand/features", None),
            ("https://docs.rs/rand", Some("crate:rand")),
            ("https://docs.rs/rand/latest", Some("crate:rand")),
            ("https://docs.rs/rand/0.8.5", Some("crate:rand")),
            ("https://docs.rs/rand/latest/rand/", Some("crate:rand")),
            (
                "https://docs.rs/rand_core/latest/rand_core/",
                Some("crate:rand-core"),
            ),
            ("https://docs.rs/crate/rand/latest", Some("crate:rand")),
            ("https://docs.rs/rand/latest/rand/fn.random.html", None),
            ("https://docs.rs/rand/latest/src/rand/lib.rs.html", None),
            ("https://docs.rs/rand/latest/rand/rngs/index.html", None),
            ("https://docs.rs/crate/rand/latest/source/", None),
            ("https://docs.rs/crate/rand/latest/features", None),
            ("https://docs.rs/releases", None),
            ("https://www.npmjs.com/package/semver", Some("npm:semver")),
            (
                "https://www.npmjs.com/package/semver/v/7.8.5",
                Some("npm:semver"),
            ),
            (
                "https://www.npmjs.com/package/@babel/core",
                Some("npm:@babel/core"),
            ),
            (
                "https://www.npmjs.com/package/@babel/core/v/7.0.0",
                Some("npm:@babel/core"),
            ),
            (
                "https://www.npmjs.com/package/semver?activeTab=versions",
                Some("npm:semver"),
            ),
            ("https://www.npmjs.com/package/semver/v/latest", None),
            ("https://www.npmjs.com/package/semver/access", None),
            ("https://www.npmjs.com/package/@babel/core/access", None),
            (
                "https://www.jsdelivr.com/package/npm/semver",
                Some("npm:semver"),
            ),
            ("https://www.jsdelivr.com/package/npm/semver/files", None),
            ("https://pypi.org/project/urllib3/", Some("pypi:urllib3")),
            (
                "https://pypi.org/project/urllib3/2.2.0/",
                Some("pypi:urllib3"),
            ),
            ("https://pypi.org/project/urllib3/files/", None),
            ("https://pypi.org/project/urllib3/2.2.0/files/", None),
            ("https://pypi.org/user/urllib3/", None),
        ] {
            assert_eq!(key(uri).as_deref(), want, "{uri}");
        }
    }

    #[test]
    fn a_page_under_a_gitlab_project_is_not_its_repository() {
        for uri in [
            "https://github.com/orgs/rust-lang",
            "https://github.com/topics/rust",
            "https://gitlab.com/group/project/tree/master",
            "https://gitlab.com/group/project/issues",
            "https://gitlab.com/group/project/-/merge_requests/1",
            "https://gitlab.com/explore/projects",
            "https://gitlab.com/groups/inkscape",
            "https://gitlab.com/dashboard/projects",
            "https://github.com/rust-random/rand?q=gen",
        ] {
            assert_eq!(Repo::from_url(uri), None, "{uri}");
        }
        // GitHub's share link and other harmless queries name the same repository.
        for uri in [
            "https://github.com/rust-random/rand?tab=readme-ov-file",
            "https://github.com/rust-random/rand?utm_source=newsletter&utm_medium=email",
            "https://github.com/rust-random/rand#readme",
        ] {
            assert_eq!(
                Repo::from_url(uri).map(|r| r.url()).as_deref(),
                Some("https://github.com/rust-random/rand"),
                "{uri}"
            );
        }
        assert!(Repo::from_url("https://gitlab.com/inkscape/inkscape").is_some());
        assert!(Repo::from_url("https://github.com/rust-random/rand").is_some());
        assert_eq!(Repo::new("gitlab.com", "group/project/-/issues/12"), None);
        assert_eq!(Repo::new("gitlab.com", "group/sub/project/-"), None);
        assert!(Repo::new("gitlab.com", "group/sub/project").is_some());
        assert!(Repo::new("gitlab.com", "group/my-project").is_some());
    }

    #[test]
    fn files_that_name_two_repositories_name_none() {
        let repo = |path: &str| Repo::new("github.com", path).unwrap();
        assert_eq!(one_repository(vec![]), None);
        assert_eq!(
            one_repository(vec![repo("a/b"), repo("a/b")]),
            Some(repo("a/b"))
        );
        assert_eq!(one_repository(vec![repo("a/b"), repo("a/c")]), None);
    }

    /// What a Wikidata P1324 value names on a forge, in the spellings and schemes editors use: a
    /// repository, no repository (an organization's page, a page under a repository), or
    /// nothing on a forge. Its search asks for 16 spellings at once.
    #[test]
    fn a_wikidata_repository_value_and_its_spellings() {
        let key = |v: &str| Repo::of_value(v).map(|r| r.map(|r| r.key().as_str().to_owned()));
        for v in [
            "https://github.com/BurntSushi/ripgrep",
            "https://github.com/BurntSushi/ripgrep.git",
            "https://github.com/burntsushi/ripgrep/",
            "http://www.github.com/BurntSushi/ripgrep",
            "git://github.com/BurntSushi/ripgrep.git",
            "https://github.com/BurntSushi/ripgrep?tab=readme-ov-file#readme",
        ] {
            assert_eq!(
                key(v),
                Some(Some("repo:github.com/burntsushi/ripgrep".to_owned())),
                "{v}"
            );
        }
        for v in [
            "https://github.com/BurntSushi/ripgrep/tree/master",
            "https://github.com/BurntSushi",
            "https://github.com/orgs/rust-lang",
            "ftp://github.com/BurntSushi/ripgrep",
            "git@github.com:BurntSushi/other.git",
        ] {
            assert_eq!(key(v), Some(None), "{v}");
        }
        for v in ["https://code.videolan.org/videolan/vlc", "not a url"] {
            assert_eq!(key(v), None, "{v}");
        }
        // An item's values: one repository in several spellings beside another host's copy is
        // that repository; another forge address beside it, or none, is no repository.
        let of = |values: &[&str]| Repo::of_values(values.iter().copied()).map(|r| r.url());
        assert_eq!(
            of(&[
                "https://github.com/BurntSushi/ripgrep.git",
                "git://github.com/burntsushi/ripgrep",
                "https://code.example/ripgrep",
            ])
            .as_deref(),
            Some("https://github.com/BurntSushi/ripgrep")
        );
        assert_eq!(
            of(&[
                "https://github.com/BurntSushi/ripgrep",
                "https://github.com/BurntSushi"
            ]),
            None
        );
        assert_eq!(
            of(&["https://github.com/a/b", "https://gitlab.com/a/b"]),
            None
        );
        assert_eq!(of(&["https://code.example/ripgrep"]), None);
        // An scp-style address of a second repository: not this repository's item alone.
        assert_eq!(
            of(&["https://github.com/a/b", "git@github.com:a/other.git"]),
            None
        );
        let repo = Repo::from_url("https://github.com/BurntSushi/ripgrep").unwrap();
        assert_eq!(repo.spellings().len(), 16);
        assert!(repo
            .spellings()
            .iter()
            .all(|v| Repo::of_value(v).flatten() == Some(repo.clone())));
        assert_eq!(
            crate::hubs::wikidata::search_any_lookup("P1324", &repo.spellings()).unwrap(),
            "https://www.wikidata.org/w/api.php?action=query&list=search&srsearch=haswbstatement%3AP1324%3Dhttps%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep%7CP1324%3Dhttps%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep.git%7CP1324%3Dhttps%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep%2F%7CP1324%3Dhttps%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep.git%2F%7CP1324%3Dhttps%3A%2F%2Fwww.github.com%2FBurntSushi%2Fripgrep%7CP1324%3Dhttps%3A%2F%2Fwww.github.com%2FBurntSushi%2Fripgrep.git%7CP1324%3Dhttps%3A%2F%2Fwww.github.com%2FBurntSushi%2Fripgrep%2F%7CP1324%3Dhttps%3A%2F%2Fwww.github.com%2FBurntSushi%2Fripgrep.git%2F%7CP1324%3Dhttp%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep%7CP1324%3Dhttp%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep.git%7CP1324%3Dhttp%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep%2F%7CP1324%3Dhttp%3A%2F%2Fgithub.com%2FBurntSushi%2Fripgrep.git%2F%7CP1324%3Dhttp%3A%2F%2Fwww.github.com%2FBurntSushi%2Fripgrep%7CP1324%3Dhttp%3A%2F%2Fwww.github.com%2FBurntSushi%2Fripgrep.git%7CP1324%3Dhttp%3A%2F%2Fwww.github.com%2FBurntSushi%2Fripgrep%2F%7CP1324%3Dhttp%3A%2F%2Fwww.github.com%2FBurntSushi%2Fripgrep.git%2F&srlimit=5&format=json"
        );
    }

    /// Of the items a search proposes, the one whose best-rank source code repositories on a
    /// forge are this repository alone: not one that names another forge repository too (an
    /// organization's), not a deprecated or outranked value, and not when two items name it.
    #[test]
    fn the_one_item_whose_source_code_is_the_repository() {
        let claim = |v: &str, rank: &str| serde_json::json!({"rank": rank, "mainsnak": {"snaktype": "value", "datavalue": {"value": v}}});
        let item = |claims: Vec<Value>| serde_json::json!({"claims": {"P1324": claims}});
        let items = |list: Vec<(&str, Value)>| -> std::collections::BTreeMap<String, Value> {
            list.into_iter().map(|(q, v)| (q.to_owned(), v)).collect()
        };
        let repo = Repo::from_url("https://github.com/BurntSushi/ripgrep").unwrap();
        let one = item(vec![
            claim("https://github.com/BurntSushi/ripgrep.git", "normal"),
            claim("https://code.example/ripgrep", "normal"),
        ]);
        assert_eq!(
            repo_item(&items(vec![("Q1", one.clone())]), &repo).as_deref(),
            Some("Q1")
        );
        // Another forge repository beside it, two items, an outranked or deprecated value.
        let org = item(vec![
            claim("https://github.com/BurntSushi/ripgrep", "normal"),
            claim("https://github.com/BurntSushi/xsv", "normal"),
        ]);
        assert_eq!(repo_item(&items(vec![("Q2", org)]), &repo), None);
        assert_eq!(
            repo_item(&items(vec![("Q1", one.clone()), ("Q3", one)]), &repo),
            None
        );
        let outranked = item(vec![
            claim("https://github.com/BurntSushi/ripgrep", "normal"),
            claim("https://code.example/ripgrep", "preferred"),
        ]);
        assert_eq!(repo_item(&items(vec![("Q4", outranked)]), &repo), None);
        let deprecated = item(vec![claim(
            "https://github.com/BurntSushi/ripgrep",
            "deprecated",
        )]);
        assert_eq!(repo_item(&items(vec![("Q5", deprecated)]), &repo), None);
    }

    #[test]
    fn software_heritage() {
        let repo = Repo::from_url("https://github.com/rust-random/rand").unwrap();
        assert_eq!(
            software_heritage_request(&repo).unwrap().url.as_str(),
            "https://archive.softwareheritage.org/api/1/origin/https://github.com/rust-random/rand/get/"
        );
        let link = parse_software_heritage(200, &fixture::read("swh-origin-rand.json"), &repo)
            .unwrap()
            .unwrap();
        assert_eq!(
            link.uri,
            "https://archive.softwareheritage.org/browse/origin/\
             ?origin_url=https%3A%2F%2Fgithub.com%2Frust-random%2Frand"
        );
        let missing = Repo::from_url("https://github.com/pubky/pinakes-no-such-repo").unwrap();
        let raw = fixture::read("swh-origin-missing.json");
        assert_eq!(parse_software_heritage(404, &raw, &missing).unwrap(), None);
        assert!(parse_software_heritage(429, b"", &repo).is_err());
    }

    /// Answers of the wrong shape are errors or absent provenance, never a panic.
    #[test]
    fn a_malformed_answer_never_panics() {
        let probe = pkg(Registry::Npm, "probe");
        for raw in [
            &br#"{"name":"probe","version":"1.0.0","dist":{"attestations":{}}}"#[..],
            br#"{"name":"probe","version":"1.0.0","dist":{"attestations":{"provenance":7}}}"#,
            br#"{"name":"probe","version":"1.0.0","dist":{"attestations":[]}}"#,
            br#"{"name":"probe","version":"1.0.0","dist":false}"#,
        ] {
            let latest = parse_npm_latest(200, raw, &probe).unwrap().unwrap();
            assert!(latest.attestations.is_none());
        }
        for raw in [&b"[]"[..], b"false", b"{}"] {
            assert!(parse_npm_latest(200, raw, &probe).is_err());
        }
    }
}
