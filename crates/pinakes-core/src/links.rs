//! Link forms: what a link names by its spelling alone, for every layer that reads one (aliases,
//! group keys, the catalogue joins, the resolvers, the API). An ISBN, a DOI, an OpenStreetMap
//! object, a MusicBrainz entity or ISRC page, a Wikidata item, a cursor feed's root, and an
//! ISRC. Each is a function of the text, and the module needs nothing else of the library: no
//! database, no request, no registry.
use serde::{Deserialize, Serialize};
use url::Url;
use utoipa::ToSchema;

/// The DOI proxy: a DOI's page is under it (`doi_page`), and the `doi` route reads it.
pub(crate) const DOI_URL: &str = "https://doi.org/";

/// The ISBN an `isbn:` link names, without hyphens and spaces and in upper case: ten digits
/// (the last may be `X`) or thirteen starting 978 or 979, with a check digit that holds.
pub fn isbn(uri: &str) -> Option<String> {
    let s = uri
        .strip_prefix("isbn:")?
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .collect::<String>()
        .to_uppercase();
    let digits: Option<Vec<u32>> = s
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if c == 'X' && i == 9 && s.len() == 10 {
                Some(10)
            } else {
                c.to_digit(10)
            }
        })
        .collect();
    let d = digits?;
    let valid = match d.len() {
        10 => {
            d.iter()
                .enumerate()
                .map(|(i, d)| (10 - i as u32) * d)
                .sum::<u32>()
                % 11
                == 0
        }
        13 => {
            d.iter()
                .enumerate()
                .map(|(i, d)| d * if i % 2 == 0 { 1 } else { 3 })
                .sum::<u32>()
                % 10
                == 0
                && (s.starts_with("978") || s.starts_with("979"))
        }
        _ => false,
    };
    valid.then_some(s)
}
/// The ISBN-13 of a normalized ISBN (`isbn`): an ISBN-10 gains the 978 prefix and a new check
/// digit; an ISBN-13 is returned as it is.
pub fn isbn13(number: &str) -> String {
    if number.len() != 10 {
        return number.to_owned();
    }
    let body = format!("978{}", &number[..9]);
    let sum: u32 = body
        .bytes()
        .enumerate()
        .map(|(i, n)| u32::from(n - b'0') * if i % 2 == 0 { 1 } else { 3 })
        .sum();
    format!("{body}{}", (10 - sum % 10) % 10)
}
/// An ISBN's page, Open Library's ISBN page `https://openlibrary.org/isbn/{ISBN}` (it redirects to
/// the edition with that ISBN when Open Library has one): an alias of the `isbn:` card
/// ([`isbn_of_page`]).
pub fn isbn_page(isbn13: &str) -> String {
    format!("https://openlibrary.org/isbn/{isbn13}")
}
/// The ISBN an Open Library ISBN page names (`openlibrary.org/isbn/{ISBN}`, any ISBN spelling,
/// with `www.`, `http` or a trailing slash), as [`isbn`] reads it. Its record (`….json`) and
/// any other path name none.
pub fn isbn_of_page(uri: &str) -> Option<String> {
    let u = Url::parse(uri).ok()?;
    if !matches!(u.scheme(), "https" | "http")
        || !matches!(u.host_str()?, "openlibrary.org" | "www.openlibrary.org")
        || u.port().is_some()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return None;
    }
    // `/isbn/{ISBN}`, with one trailing slash at most.
    let path = u.path().strip_prefix("/isbn/")?;
    let number = path.strip_suffix('/').unwrap_or(path);
    if number.is_empty() || number.contains('/') {
        return None;
    }
    let number = percent_encoding::percent_decode_str(number)
        .decode_utf8()
        .ok()?;
    isbn(&format!("isbn:{number}"))
}
/// An arXiv id without its version: `2101.00001` (new style) or `hep-th/9901001` (old style). A
/// trailing `.pdf` and a version (`v2`) are dropped.
pub fn arxiv_id(value: &str) -> Option<String> {
    use crate::forms::plain;
    let value = value.strip_suffix(".pdf").unwrap_or(value);
    let base = match value.rfind('v') {
        Some(at) if at > 0 && plain(&value[at + 1..], 3, |c| c.is_ascii_digit()) => &value[..at],
        _ => value,
    };
    let new_style = base.split_once('.').is_some_and(|(ym, n)| {
        plain(ym, 4, |c| c.is_ascii_digit())
            && ym.len() == 4
            && (4..=5).contains(&n.len())
            && n.bytes().all(|b| b.is_ascii_digit())
    });
    let old_style = base.split_once('/').is_some_and(|(archive, n)| {
        plain(archive, 20, |c| {
            c.is_ascii_lowercase() || c == '-' || c == '.'
        }) && n.len() == 7
            && n.bytes().all(|b| b.is_ascii_digit())
    });
    (new_style || old_style).then(|| base.to_owned())
}

/// The abstract page an arXiv paper link names, its version kept: an `abs`, `pdf` or `html` link
/// (`/{kind}/{id}`, `{id}v{n}`, a PDF's `.pdf`, a trailing slash) on `arxiv.org`, `www.arxiv.org`
/// or `export.arxiv.org`, over http or https, is `https://arxiv.org/abs/{id}` or
/// `https://arxiv.org/abs/{id}v{n}`: the same paper (that version of it) in another format. A link
/// with a query other than tracking parameters is none (the alias rule `arxiv`).
pub fn arxiv_page(uri: &str) -> Option<String> {
    // Tracking parameters go first (`alias::untracked`), as for every rule; any other query stays.
    let url =
        url::Url::parse(&crate::alias::untracked(uri).unwrap_or_else(|| uri.to_owned())).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !matches!(
            url.host_str()?,
            "arxiv.org" | "www.arxiv.org" | "export.arxiv.org"
        )
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
    {
        return None;
    }
    let path = url.path().strip_prefix('/')?;
    let (kind, rest) = path.split_once('/')?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let rest = match kind {
        "pdf" => rest.strip_suffix(".pdf").unwrap_or(rest),
        "abs" | "html" => rest,
        _ => return None,
    };
    let id = arxiv_id(rest)?;
    let version = rest.get(id.len()..)?;
    let versioned = version.is_empty()
        || version.strip_prefix('v').is_some_and(|n| {
            crate::forms::plain(n, 3, |c| c.is_ascii_digit()) && !n.starts_with('0')
        });
    (rest.starts_with(id.as_str()) && versioned).then(|| format!("https://arxiv.org/abs/{rest}"))
}

/// A DOI's page on the DOI proxy, `https://doi.org/{DOI}`: an alias of the `doi:` card. A `%`,
/// `?` or `#` in the DOI is percent-encoded, so the page's path reads back as the DOI ([`doi`]).
pub fn doi_page(number: &str) -> String {
    let path = number
        .replace('%', "%25")
        .replace('?', "%3F")
        .replace('#', "%23");
    format!("{DOI_URL}{path}")
}
/// The DOI a `doi:` link or a page on the DOI proxy (`doi.org`, `dx.doi.org`) names, in lower
/// case: a prefix `10.` and four to nine digits, a suffix, at most 512 bytes, no white space.
pub fn doi(uri: &str) -> Option<String> {
    let raw = if let Some(s) = uri.strip_prefix("doi:") {
        s.to_owned()
    } else {
        let u = Url::parse(uri).ok()?;
        if !matches!(u.host_str(), Some("doi.org" | "dx.doi.org")) {
            return None;
        }
        percent_encoding::percent_decode_str(u.path().trim_start_matches('/'))
            .decode_utf8()
            .ok()?
            .into_owned()
    };
    let (prefix, suffix) = raw.split_once('/')?;
    (prefix.starts_with("10.")
        && (4..=9).contains(&prefix[3..].len())
        && prefix[3..].bytes().all(|b| b.is_ascii_digit())
        && !suffix.is_empty()
        && raw.len() <= 512
        && !raw.chars().any(|c| c.is_control() || c.is_whitespace()))
    .then(|| raw.to_lowercase())
}

/// Dataset roots are shared even when an author tags an arbitrary query variant.
pub fn canonical_root(uri: &str) -> Option<String> {
    let u = Url::parse(uri).ok()?;
    match (u.host_str()?, u.path()) {
        ("api.btcmap.org", "/v4/events") => Some("https://api.btcmap.org/v4/events".into()),
        ("portal.einundzwanzig.space", "/api/changes" | "/api/meetup-events") => {
            Some("https://portal.einundzwanzig.space/api/changes".into())
        }
        _ => None,
    }
}

/// An OpenStreetMap object: its type (`node`, `way`, `relation`) and its id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize, Serialize, ToSchema)]
pub struct OsmId {
    #[serde(rename = "type")]
    pub osm_type: String,
    pub id: i64,
}
impl OsmId {
    pub fn key(&self) -> String {
        format!("{}/{}", self.osm_type, self.id)
    }
    pub fn lookup_id(&self) -> String {
        format!(
            "{}{}",
            match self.osm_type.as_str() {
                "node" => "N",
                "way" => "W",
                _ => "R",
            },
            self.id
        )
    }
    pub fn uri(&self) -> String {
        format!("https://www.openstreetmap.org/{}", self.key())
    }
}

pub mod osm {
    //! OpenStreetMap object links.
    use super::OsmId;

    /// An OSM object named by its canonical URL or an alias of it: `/{type}/{id}` with an optional
    /// trailing slash or query, `/{type}/{id}/history[/{version}]`, `/edit?{type}={id}`, object
    /// shortlinks `/go/<code>?{type}={id}`, the editing API
    /// `api.openstreetmap.org/api/0.6/{type}/{id}[/full][.json|.xml]` (`full` for ways and
    /// relations) and Nominatim `details`/`ui/details.html?osmtype=N|W|R&osmid=` (each exactly once,
    /// without `place_id` or `postcode`). `/edit` and shortlinks name exactly one object. Every alias
    /// resolves through the shared `osm_place` row and carries the same `osm:` group key.
    pub fn parse_id(uri: &str) -> Option<OsmId> {
        let url = url::Url::parse(uri).ok()?;
        let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.port().is_some()
        {
            return None;
        }
        let path = url.path().strip_prefix('/')?;
        let (osm_type, digits) = match host.as_str() {
            "www.openstreetmap.org" | "openstreetmap.org" | "osm.org" | "www.osm.org" => {
                // osm.org's Share → Short link on an object page is `/go/<code>?way=N`, whose
                // permalink redirects to `/way/N`; the code is only the map centre.
                let shortlink = path
                    .strip_prefix("go/")
                    .is_some_and(|code| shortlink(code).is_some());
                if path == "edit" || shortlink {
                    let mut found = url
                        .query_pairs()
                        .filter(|(k, _)| matches!(k.as_ref(), "node" | "way" | "relation"));
                    let (k, v) = found.next()?;
                    if found.next().is_some() {
                        return None;
                    }
                    (k.into_owned(), v.into_owned())
                } else {
                    let path = path.strip_suffix('/').unwrap_or(path);
                    let mut parts = path.split('/');
                    let (osm_type, digits) = (parts.next()?, parts.next()?);
                    match (parts.next(), parts.next(), parts.next()) {
                        (None, _, _) | (Some("history"), None, _) => {}
                        (Some("history"), Some(version), None) if positive(version).is_some() => {}
                        _ => return None,
                    }
                    (osm_type.to_owned(), digits.to_owned())
                }
            }
            "api.openstreetmap.org" => {
                let rest = path.strip_prefix("api/0.6/")?;
                let rest = [".json", ".xml"]
                    .iter()
                    .find_map(|ext| rest.strip_suffix(ext))
                    .unwrap_or(rest);
                let (osm_type, rest) = rest.split_once('/')?;
                let digits = match rest.split_once('/') {
                    Some((digits, "full")) if osm_type != "node" => digits,
                    Some(_) => return None,
                    None => rest,
                };
                (osm_type.to_owned(), digits.to_owned())
            }
            "nominatim.openstreetmap.org" if matches!(path, "details" | "ui/details.html") => {
                // Nominatim's details endpoint reads `place_id`, then `postcode`, before `osmtype`,
                // and accepts only N, W and R; anything ambiguous is not an alias.
                let only = |name: &str| {
                    let mut values = url.query_pairs().filter(|(k, _)| k == name);
                    let (_, value) = values.next()?;
                    values.next().is_none().then(|| value.into_owned())
                };
                if url
                    .query_pairs()
                    .any(|(k, _)| matches!(k.as_ref(), "place_id" | "postcode"))
                {
                    return None;
                }
                let osm_type = match only("osmtype")?.as_str() {
                    "N" => "node",
                    "W" => "way",
                    "R" => "relation",
                    _ => return None,
                };
                (osm_type.to_owned(), only("osmid")?)
            }
            _ => return None,
        };
        if !matches!(osm_type.as_str(), "node" | "way" | "relation") {
            return None;
        }
        Some(OsmId {
            osm_type,
            id: positive(&digits)?,
        })
    }
    /// The latitude, longitude and zoom an openstreetmap.org shortlink code names
    /// (openstreetmap-website `ShortLink.decode`): Morton-interleaved x/y, 3 bits each per character,
    /// `@` as the legacy `~`, and up to two trailing `-` for partial zoom levels.
    pub fn shortlink(code: &str) -> Option<(f64, f64, f64)> {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_~";
        let digits = code.trim_end_matches('-');
        let dashes = code.len() - digits.len();
        if digits.is_empty() || digits.len() > 10 || dashes > 2 {
            return None;
        }
        let (mut x, mut y, mut z) = (0u64, 0u64, 0u32);
        for c in digits.bytes() {
            let mut t = ALPHABET
                .iter()
                .position(|a| *a == if c == b'@' { b'~' } else { c })?
                as u64;
            for _ in 0..3 {
                x = (x << 1) | u64::from(t & 32 != 0);
                t <<= 1;
                y = (y << 1) | u64::from(t & 32 != 0);
                t <<= 1;
            }
            z += 3;
        }
        x <<= 32 - z;
        y <<= 32 - z;
        let scale = 4_294_967_296.0;
        Some((
            y as f64 * 180.0 / scale - 90.0,
            x as f64 * 360.0 / scale - 180.0,
            f64::from(z) - 8.0 - [0.0, 2.0, 1.0][dashes],
        ))
    }
    /// A positive decimal id without sign or leading zero that fits in i64.
    fn positive(digits: &str) -> Option<i64> {
        if digits.is_empty()
            || digits.starts_with('0')
            || !digits.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        digits.parse::<i64>().ok().filter(|id| *id > 0)
    }
}

/// The level of a MusicBrainz entity. A key never crosses levels: a recording joins recordings,
/// a release group joins release groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MbKind {
    Recording,
    Release,
    ReleaseGroup,
    Artist,
}
impl MbKind {
    /// The entity's name in the MusicBrainz API and in its key namespace.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Release => "release",
            Self::ReleaseGroup => "release-group",
            Self::Artist => "artist",
        }
    }
    pub(crate) fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "recording" => Self::Recording,
            "release" => Self::Release,
            "release-group" | "release_group" => Self::ReleaseGroup,
            "artist" => Self::Artist,
            _ => return None,
        })
    }
}

/// Whether `s` is an MBID in its canonical form ([`mbid`], lower case): the check every reader of
/// a Wikidata item's MusicBrainz IDs leaves other values out by (`hubs::wikidata::single`,
/// `only`), so a value is read alike whichever side compares it.
pub fn is_mbid(s: &str) -> bool {
    mbid(s).as_deref() == Some(s)
}
/// A canonical MBID: 36 bytes, lower-case hex in 8-4-4-4-12 groups. Upper case is folded; any
/// other spelling is refused.
pub fn mbid(s: &str) -> Option<String> {
    let s = s.to_ascii_lowercase();
    let groups: Vec<&str> = s.split('-').collect();
    let shape = groups.iter().map(|g| g.len()).collect::<Vec<_>>() == [8, 4, 4, 4, 12];
    (shape
        && groups
            .iter()
            .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit())))
    .then_some(s)
}
/// A Wikidata item ID: `Q` and 1–12 digits without a leading zero.
pub fn qid(s: &str) -> Option<String> {
    let digits = s.strip_prefix('Q')?;
    ((1..=12).contains(&digits.len())
        && !digits.starts_with('0')
        && digits.bytes().all(|b| b.is_ascii_digit()))
    .then(|| s.to_owned())
}

/// An ISRC as keys and facts store it: upper case without hyphens or spaces, two letters (the
/// country), three letters or digits (the registrant) and seven digits.
pub fn isrc(code: &str) -> Option<String> {
    let code: String = code
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .collect::<String>()
        .to_ascii_uppercase();
    let b = code.as_bytes();
    (b.len() == 12
        && b[..2].iter().all(u8::is_ascii_uppercase)
        && b[2..5].iter().all(u8::is_ascii_alphanumeric)
        && b[5..].iter().all(u8::is_ascii_digit))
    .then_some(code)
}

pub mod musicbrainz {
    //! MusicBrainz page links.
    use super::{mbid, MbKind};

    /// A MusicBrainz page's path segments after `/ws/2/` when it has one (`musicbrainz.org`,
    /// `www.` and `beta.`, http or https, a trailing slash and parameters dropped).
    fn page_segments(uri: &str) -> Option<Vec<String>> {
        let url = url::Url::parse(uri).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !matches!(
                url.host_str()?,
                "musicbrainz.org" | "www.musicbrainz.org" | "beta.musicbrainz.org"
            )
        {
            return None;
        }
        let mut segments: Vec<String> = url
            .path_segments()?
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if segments.get(..2) == Some(&["ws".to_owned(), "2".to_owned()]) {
            segments.drain(..2);
        }
        Some(segments)
    }
    /// A link to a recording, release, release group or artist (its page or its web service
    /// record): the entity, its MBID and its page `https://musicbrainz.org/{kind}/{mbid}`.
    pub fn entity_link(uri: &str) -> Option<(MbKind, String, String)> {
        let segments = page_segments(uri)?;
        let [kind, id] = segments.as_slice() else {
            return None;
        };
        let kind = match kind.as_str() {
            "recording" => MbKind::Recording,
            "release" => MbKind::Release,
            "release-group" => MbKind::ReleaseGroup,
            "artist" => MbKind::Artist,
            _ => return None,
        };
        let mbid = mbid(id)?;
        let page = entity_page(kind, &mbid);
        Some((kind, mbid, page))
    }
    /// An entity's page, `https://musicbrainz.org/{kind}/{mbid}`, for a canonical MBID.
    pub fn entity_page(kind: MbKind, mbid: &str) -> String {
        format!("https://musicbrainz.org/{}/{mbid}", kind.as_str())
    }
    /// An ISRC's page, `https://musicbrainz.org/isrc/{ISRC}`, for an ISRC as keys store it.
    pub fn isrc_page(isrc: &str) -> String {
        format!("https://musicbrainz.org/isrc/{isrc}")
    }
    /// A link to an ISRC's page (`/isrc/{ISRC}`): the ISRC as keys store it and its page.
    pub fn isrc_link(uri: &str) -> Option<(String, String)> {
        let segments = page_segments(uri)?;
        let ["isrc", code] = segments.iter().map(String::as_str).collect::<Vec<_>>()[..] else {
            return None;
        };
        let isrc = super::isrc(code)?;
        let page = isrc_page(&isrc);
        Some((isrc, page))
    }
}

pub mod wikidata {
    //! Wikidata item links.
    use super::qid;

    /// The item a Wikidata item link names, with the link's canonical form
    /// (`https://www.wikidata.org/wiki/{Q-id}`): `/wiki/Q…`, `/entity/Q…` and
    /// `/wiki/Special:EntityPage/Q…`, on `www.`, `m.` or the bare host.
    pub fn item_link(uri: &str) -> Option<(String, String)> {
        let url = url::Url::parse(uri).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !matches!(
                url.host_str()?,
                "www.wikidata.org" | "m.wikidata.org" | "wikidata.org"
            )
        {
            return None;
        }
        let id = url
            .path()
            .strip_prefix("/wiki/Special:EntityPage/")
            .or_else(|| url.path().strip_prefix("/wiki/"))
            .or_else(|| url.path().strip_prefix("/entity/"))?;
        let qid = qid(id)?;
        let canonical = item_page(&qid);
        Some((qid, canonical))
    }
    /// An item's page, `https://www.wikidata.org/wiki/{Q-id}`: the root of every link to it.
    pub fn item_page(qid: &str) -> String {
        format!("https://www.wikidata.org/wiki/{qid}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every spelling of a MusicBrainz entity or ISRC page is one link; other pages are not.
    #[test]
    fn musicbrainz_links_name_their_entity() {
        let recording = "b1a9c0e9-d987-4042-ae91-78d6a3267d69";
        for uri in [
            "https://musicbrainz.org/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69",
            "http://musicbrainz.org/recording/B1A9C0E9-D987-4042-AE91-78D6A3267D69/",
            "https://beta.musicbrainz.org/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69",
            "https://www.musicbrainz.org/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69?x=1",
            "https://musicbrainz.org/ws/2/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69?inc=isrcs&fmt=json",
        ] {
            assert_eq!(
                musicbrainz::entity_link(uri),
                Some((
                    MbKind::Recording,
                    recording.to_owned(),
                    format!("https://musicbrainz.org/recording/{recording}")
                )),
                "{uri}"
            );
        }
        let group = "https://musicbrainz.org/release-group/1f2e3d4c-5b6a-4978-8695-a4b3c2d1e0f9";
        assert_eq!(
            musicbrainz::entity_link(group).map(|(kind, ..)| kind),
            Some(MbKind::ReleaseGroup)
        );
        assert_eq!(
            musicbrainz::isrc_link("https://musicbrainz.org/isrc/gbum71029604"),
            Some((
                "GBUM71029604".to_owned(),
                "https://musicbrainz.org/isrc/GBUM71029604".to_owned()
            ))
        );
        for other in [
            "https://musicbrainz.org/artist/a74b1b7f-71a5-4011-9441-d0b5e4122711/releases",
            "https://musicbrainz.org/work/a74b1b7f-71a5-4011-9441-d0b5e4122711",
            "https://musicbrainz.org/recording/not-an-mbid",
            "https://musicbrainz.org.evil.example/recording/b1a9c0e9-d987-4042-ae91-78d6a3267d69",
            "https://musicbrainz.org/isrc/NOTANISRC",
            "ftp://musicbrainz.org/isrc/GBUM71029604",
        ] {
            assert!(
                musicbrainz::entity_link(other).is_none()
                    && musicbrainz::isrc_link(other).is_none(),
                "{other}"
            );
        }
    }
}
