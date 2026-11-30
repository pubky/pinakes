//! The plain forms an ID is checked in and a value is written into a link in: one reading for
//! the sources' kit (`sources::kit`), the lookups, the app stores' IDs (`app_ids`) and the Pubky
//! apps' client links. They need nothing else of the library.
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// Characters kept as they are in a path segment or query value.
pub const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// A value for a link's path segment or query: everything but letters, digits and `-._~`
/// percent-encoded.
pub fn encode(value: &str) -> String {
    utf8_percent_encode(value, COMPONENT).to_string()
}

/// As `COMPONENT`, keeping `/` (a DOI, a repository path, a path-like ID).
pub const PATH: &AsciiSet = &COMPONENT.remove(b'/');

/// A value for a link's path, `/` kept: everything but letters, digits and `-._~/`
/// percent-encoded.
pub fn encode_path(value: &str) -> String {
    utf8_percent_encode(value, PATH).to_string()
}

/// A plain identifier: non-empty, at most `max` bytes, and only the characters `ok` allows.
pub fn plain(value: &str, max: usize, ok: impl Fn(char) -> bool) -> bool {
    !value.is_empty() && value.len() <= max && value.chars().all(ok)
}

/// Positive decimal digits without a leading zero, at most 20 (an ID).
pub fn digits(value: &str) -> bool {
    plain(value, 20, |c| c.is_ascii_digit()) && !value.starts_with('0')
}

/// A text that says something: trimmed, `None` when nothing is left.
pub fn present(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A character inside a word (for the search's word starts), outside the scripts written without
/// spaces ([`unspaced_script`]): a letter or digit (`char::is_alphanumeric`, which counts most
/// vowel signs as letters), or a combining mark or joiner a word is written with (combining
/// diacritics, so an accent written apart, Hebrew points, Arabic vowel marks, the viramas and
/// other marks of the Indic scripts, ZWNJ and ZWJ).
pub fn word_char(c: char) -> bool {
    // A script written without spaces has no word starts of its own: a Latin word right after
    // one starts there (`AI` in `我的AI助手`).
    !unspaced_script(c)
        && (c.is_alphanumeric()
            || matches!(
            u32::from(c),
            0x0300..=0x036F // combining diacritical marks
                | 0x0483..=0x0489 // Cyrillic combining marks
                | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7 // Hebrew points
                | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 // Arabic marks
                | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7..=0x06E8 | 0x06EA..=0x06ED
                | 0x0900..=0x0963 | 0x0966..=0x0DFF // Indic scripts, but the dandas
                | 0x1AB0..=0x1AFF // combining diacritical marks extended
                | 0x1DC0..=0x1DFF // combining diacritical marks supplement
                | 0x200C..=0x200D // ZWNJ, ZWJ
                | 0x20D0..=0x20FF // combining marks for symbols
                | 0xFE20..=0xFE2F // combining half marks
            ))
}
/// A letter of a script written without spaces between words.
pub fn unspaced_script(c: char) -> bool {
    matches!(
        u32::from(c),
        0x0E00..=0x0EFF // Thai, Lao
            | 0x0F00..=0x0FFF // Tibetan
            | 0x1000..=0x109F // Myanmar
            | 0x1780..=0x17FF // Khmer
            | 0x1980..=0x19DF // New Tai Lue
            | 0x1A00..=0x1AAF // Buginese, Tai Tham
            | 0x1B00..=0x1B7F // Balinese
            | 0x3005..=0x303C // ideographic marks, Hangzhou numerals, kana repeat marks
            | 0x3040..=0x30FF // Hiragana, Katakana
            | 0x3100..=0x312F // Bopomofo
            | 0x31A0..=0x31BF // Bopomofo extended
            | 0x31F0..=0x31FF // Katakana extensions
            | 0x3400..=0x4DBF // CJK extension A
            | 0x4E00..=0x9FFF // CJK
            | 0xA000..=0xA4CF // Yi
            | 0xA980..=0xA9DF // Javanese
            | 0xA9E0..=0xA9FF // Myanmar extended-B
            | 0xAA60..=0xAA7F // Myanmar extended-A
            | 0xAA80..=0xAADF // Tai Viet
            | 0xF900..=0xFAFF // CJK compatibility
            | 0xFF66..=0xFF9F // halfwidth Katakana
            | 0x1950..=0x197F // Tai Le
            | 0x11700..=0x1174F // Ahom
            | 0x17000..=0x18D7F // Tangut, Khitan
            | 0x1AFF0..=0x1B2FF // Kana extensions and supplement, Nushu
            | 0x20000..=0x3FFFF // CJK extensions
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `encode` on what each of its callers wrote before they shared it: the sources' kit and
    /// the lookups (a path segment, a query value) and the Pubky apps' client links (an
    /// object's ID or path in a client's URL template).
    #[test]
    fn a_value_is_encoded_one_way() {
        for (value, encoded) in [
            ("", ""),
            ("Stardew_Valley-1.5~", "Stardew_Valley-1.5~"),
            ("AZaz09-._~", "AZaz09-._~"),
            ("a/b c?d", "a%2Fb%20c%3Fd"),
            ("10.1000/x<y>", "10.1000%2Fx%3Cy%3E"),
            ("a+b&c=d#e%f", "a%2Bb%26c%3Dd%23e%25f"),
            ("!*'();:@$,[]", "%21%2A%27%28%29%3B%3A%40%24%2C%5B%5D"),
            ("\"<>\\^`{|}", "%22%3C%3E%5C%5E%60%7B%7C%7D"),
            ("\t\n\u{7f}", "%09%0A%7F"),
            ("Zürich", "Z%C3%BCrich"),
            ("東京/🎵", "%E6%9D%B1%E4%BA%AC%2F%F0%9F%8E%B5"),
            (
                "pubky://o1gg96ewuojmopcjbz8895478wdtxtzzuxnfjjz8o8e77csa1ngo/pub/pubky.app/posts/0032SSN7Q4EVG",
                "pubky%3A%2F%2Fo1gg96ewuojmopcjbz8895478wdtxtzzuxnfjjz8o8e77csa1ngo%2Fpub%2Fpubky.app%2Fposts%2F0032SSN7Q4EVG",
            ),
        ] {
            assert_eq!(encode(value), encoded, "{value}");
        }
        // `encode_path` on the lookups' DOIs and repository paths and the also-on templates'
        // path-like IDs: the same, with `/` kept.
        for (value, encoded) in [
            ("10.1000/x<y>", "10.1000/x%3Cy%3E"),
            ("tokio-rs/tokio", "tokio-rs/tokio"),
            ("a/b c?d", "a/b%20c%3Fd"),
            ("Stardew_Valley-1.5~", "Stardew_Valley-1.5~"),
            ("tt0111161", "tt0111161"),
            ("name/Zürich#1", "name/Z%C3%BCrich%231"),
            ("", ""),
        ] {
            assert_eq!(encode_path(value), encoded, "{value}");
            assert_eq!(
                encode_path(value),
                encode(value).replace("%2F", "/"),
                "{value}"
            );
        }
        // Every ASCII character but letters, digits and `-._~` is written as `%XX`.
        for byte in 0u8..128 {
            let c = char::from(byte);
            let kept = c.is_ascii_alphanumeric() || "-._~".contains(c);
            let expected = if kept {
                c.to_string()
            } else {
                format!("%{byte:02X}")
            };
            assert_eq!(encode(&c.to_string()), expected, "{byte}");
        }
    }

    /// `plain` on the checks its callers made with their own copies: the kit's and the lookups'
    /// identifiers and the app stores' IDs.
    #[test]
    fn a_plain_identifier() {
        let word = |c: char| c.is_ascii_alphanumeric() || "._".contains(c);
        let digit = |c: char| c.is_ascii_digit();
        for (value, max, ok, expected) in [
            (
                "org.thoughtcrime.securesms",
                200,
                &word as &dyn Fn(char) -> bool,
                true,
            ),
            ("signal-desktop", 40, &word, false),
            ("", 200, &word, false),
            ("874139669", 20, &digit, true),
            ("87413966x", 20, &digit, false),
            ("٣", 20, &digit, false),
            ("12345678901234567890", 20, &digit, true),
            ("123456789012345678901", 20, &digit, false),
            // The cap is in bytes, not characters.
            ("éé", 4, &|_| true, true),
            ("ééé", 4, &|_| true, false),
            ("a b", 200, &word, false),
            ("a\n", 200, &word, false),
        ] {
            assert_eq!(plain(value, max, ok), expected, "{value:?}");
        }
    }

    /// `digits` on the IDs the lookups, their Wikidata properties and the App Store ID read
    /// with their own copies.
    #[test]
    fn a_decimal_id() {
        for id in [
            "1",
            "9",
            "10",
            "874139669",
            "240109189",
            "12345678901234567890",
        ] {
            assert!(digits(id), "{id}");
        }
        for id in [
            "",
            "0",
            "01",
            "0874139669",
            "123456789012345678901",
            "-1",
            "+1",
            "1.0",
            "1 ",
            " 1",
            "1e3",
            "12a",
            "PMC123",
            "١٢٣",
            "１２３",
        ] {
            assert!(!digits(id), "{id}");
        }
    }
}
