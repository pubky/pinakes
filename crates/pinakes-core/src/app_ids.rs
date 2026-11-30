//! The IDs app stores give their apps, as their links spell them: one reading for the store
//! sources (`sources::{app_store, google_play, fdroid, flathub, snap_store}`) and the `apps`
//! lookup family, so a link that is no app on one is no app on the other (a store's own pages
//! never become apps).

/// A plain value: non-empty, at most `max` bytes, every character allowed by `ok`.
fn plain(value: &str, max: usize, ok: impl Fn(char) -> bool) -> bool {
    !value.is_empty() && value.len() <= max && value.chars().all(ok)
}

/// An Android package (Google Play and F-Droid): dot-separated segments of letters, digits and
/// `_`, each starting with a letter.
pub fn android_package(value: &str) -> bool {
    plain(value, 200, |c| {
        c.is_ascii_alphanumeric() || "._".contains(c)
    }) && value.contains('.')
        && value
            .split('.')
            .all(|s| s.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()))
}

/// An F-Droid site language (`en`, `fr`, `zh_Hant`, `pt_BR`).
fn fdroid_language(s: &str) -> bool {
    let (lang, region) = s.split_once(['_', '-']).unwrap_or((s, "AA"));
    (2..=3).contains(&lang.len())
        && lang.bytes().all(|b| b.is_ascii_lowercase())
        && (2..=4).contains(&region.len())
        && region.bytes().all(|b| b.is_ascii_alphabetic())
}

/// The package an F-Droid package page names, by the non-empty segments of its path:
/// `/packages/{package}`, with or without a site language before it (`/en/`, `/zh_Hant/`). A
/// page under it, another page of the site and a name that is no Android package name none.
/// Whether the link is on F-Droid is `fdroid_link`'s to check.
fn fdroid_package<'a>(segments: &[&'a str]) -> Option<&'a str> {
    let package = match segments {
        ["packages", package] => package,
        [language, "packages", package] if fdroid_language(language) => package,
        _ => return None,
    };
    android_package(package).then_some(*package)
}

/// The package an F-Droid link names: a package page (`fdroid_package`) on `f-droid.org` or
/// `www.f-droid.org`, with no port, user name or password. One reading for the F-Droid source
/// and the `apps` lookups, so neither takes a link the other does not.
pub fn fdroid_link(url: &url::Url) -> Option<String> {
    if !matches!(url.host_str()?, "f-droid.org" | "www.f-droid.org")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    fdroid_package(&segments).map(str::to_owned)
}

/// An App Store ID: digits, no leading zero.
pub fn app_store_id(value: &str) -> bool {
    plain(value, 20, |c| c.is_ascii_digit()) && !value.starts_with('0')
}

/// A Flathub app ID: a reverse-DNS name of at least three non-empty parts of letters, digits,
/// `_` and `-` (`org.signal.Signal`), in its own case.
pub fn flathub_id(value: &str) -> bool {
    plain(value, 255, |c| {
        c.is_ascii_alphanumeric() || "._-".contains(c)
    }) && value.split('.').count() >= 3
        && value.split('.').all(|part| !part.is_empty())
}

/// snapcraft.io's own pages at its root, which are no snaps.
pub const SNAPCRAFT_PAGES: &[&str] = &[
    "about",
    "account",
    "blog",
    "docs",
    "first-snap",
    "iot",
    "login",
    "logout",
    "publisher",
    "search",
    "snaps",
    "store",
    "tutorials",
];

/// A snap name: lower-case letters, digits and `-`, at most 40, with a letter, not starting or
/// ending with `-`, and none of snapcraft.io's own pages.
pub fn snap_name(value: &str) -> bool {
    plain(value, 40, |c| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'
    }) && !value.starts_with('-')
        && !value.ends_with('-')
        && value.bytes().any(|b| b.is_ascii_lowercase())
        && !SNAPCRAFT_PAGES.contains(&value)
}

/// A Microsoft Store ID: 12 letters and digits, in upper case.
pub fn msstore_id(value: &str) -> Option<String> {
    (value.len() == 12 && value.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| value.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert!(android_package("org.thoughtcrime.securesms"));
        assert!(!android_package("securesms") && !android_package("org.1x"));
        assert!(app_store_id("874139669") && !app_store_id("0874139669"));
        assert!(flathub_id("org.signal.Signal"));
        assert!(!flathub_id("org..Signal") && !flathub_id("signal.Signal"));
        assert!(snap_name("signal-desktop") && snap_name("1password"));
        for page in [
            "store", "blog", "docs", "123", "-signal", "signal-", "Signal",
        ] {
            assert!(!snap_name(page), "{page}");
        }
        assert_eq!(msstore_id("9nksqgp7f2nh").as_deref(), Some("9NKSQGP7F2NH"));
        assert_eq!(msstore_id("short"), None);
    }

    /// The one reading of an F-Droid link's host: `f-droid.org` or `www.f-droid.org`, with no
    /// port, user name or password, for the F-Droid source and the `apps` lookups alike.
    #[test]
    fn fdroid_links() {
        let link = |uri: &str| fdroid_link(&url::Url::parse(uri).unwrap());
        for uri in [
            "https://f-droid.org/packages/de.danoeh.antennapod",
            "https://f-droid.org/packages/de.danoeh.antennapod/",
            "http://f-droid.org/en/packages/de.danoeh.antennapod/",
            "https://www.f-droid.org/pt_BR/packages/de.danoeh.antennapod/",
            "https://F-Droid.org/packages/de.danoeh.antennapod?x=1#top",
        ] {
            assert_eq!(link(uri).as_deref(), Some("de.danoeh.antennapod"), "{uri}");
        }
        for uri in [
            "https://www.www.f-droid.org/packages/de.danoeh.antennapod",
            "https://m.f-droid.org/packages/de.danoeh.antennapod",
            "https://f-droid.org.example.org/packages/de.danoeh.antennapod",
            "https://example.org/packages/de.danoeh.antennapod",
            "https://f-droid.org:8443/packages/de.danoeh.antennapod",
            "https://user@f-droid.org/packages/de.danoeh.antennapod",
            "https://user:secret@f-droid.org/packages/de.danoeh.antennapod",
            "https://:secret@f-droid.org/packages/de.danoeh.antennapod",
            "https://f-droid.org/en/packages/de.danoeh.antennapod/screenshots",
            "https://f-droid.org/packages/antennapod",
            "https://f-droid.org/",
        ] {
            assert_eq!(link(uri), None, "{uri}");
        }
    }

    /// The one reading of an F-Droid package page's path, on the paths the F-Droid source and
    /// the `apps` lookups each read before they shared it.
    #[test]
    fn fdroid_package_pages() {
        const ANTENNAPOD: &str = "de.danoeh.antennapod";
        for path in [
            "packages/de.danoeh.antennapod",
            "en/packages/de.danoeh.antennapod",
            "fr/packages/de.danoeh.antennapod",
            "zh_Hant/packages/de.danoeh.antennapod",
            "pt_BR/packages/de.danoeh.antennapod",
            "pt-BR/packages/de.danoeh.antennapod",
            "fil/packages/de.danoeh.antennapod",
        ] {
            let segments: Vec<&str> = path.split('/').collect();
            assert_eq!(fdroid_package(&segments), Some(ANTENNAPOD), "{path}");
        }
        assert_eq!(
            fdroid_package(&["zh_Hant", "packages", "org.videolan.vlc"]),
            Some("org.videolan.vlc")
        );
        for path in [
            "",
            "packages",
            "en/packages",
            // No Android package name.
            "packages/antennapod",
            "en/packages/antennapod",
            "en/packages/de.danoeh.1antennapod",
            "en/packages/x",
            // No site language.
            "english/packages/de.danoeh.antennapod",
            "repo/packages/org.videolan.vlc",
            "e/packages/de.danoeh.antennapod",
            "EN/packages/de.danoeh.antennapod",
            "en_B/packages/de.danoeh.antennapod",
            "en_Hants/packages/de.danoeh.antennapod",
            "en_U1/packages/de.danoeh.antennapod",
            // A page under the package's, and the site's other pages.
            "en/packages/org.videolan.vlc/screenshots",
            "packages/org.videolan.vlc/screenshots",
            "en/docs/packages/org.videolan.vlc",
            "en/categories/packages/x",
            "en/categories/internet",
            "en/docs",
            "Packages/de.danoeh.antennapod",
        ] {
            let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            assert_eq!(fdroid_package(&segments), None, "{path}");
        }
    }
}
