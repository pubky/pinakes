//! Legal Entity Identifiers as keys, cards and the `gleif` catalogue store them: the check of a
//! LEI and the entity's page.

/// A valid LEI (ISO 17442: 18 characters, 2 check digits, MOD 97-10), in upper case.
pub fn lei(value: &str) -> Option<String> {
    let lei = value.trim().to_ascii_uppercase();
    // Bytes, not string slices: a link may carry any character.
    let b = lei.as_bytes();
    let shape = b.len() == 20
        && b[..18].iter().all(u8::is_ascii_alphanumeric)
        && b[18..].iter().all(u8::is_ascii_digit);
    if !shape {
        return None;
    }
    let mut rest = 0u32;
    for b in lei.bytes() {
        rest = if b.is_ascii_digit() {
            (rest * 10 + u32::from(b - b'0')) % 97
        } else {
            (rest * 100 + u32::from(b - b'A' + 10)) % 97
        };
    }
    (rest == 1).then_some(lei)
}

/// The LEI's address on gleif.org, from the LEI alone. It redirects to the record's page on the
/// search site (`page_url`), which names the LEI only in its fragment, so a link to that page
/// keeps none of it.
pub fn page(lei: &str) -> String {
    format!("https://www.gleif.org/lei/{lei}")
}
