//! Which cards are a music object's, for the read-side reuse within an exact music group
//! (`api::music_identity`).

/// Whether a card is a music object's: one of the four music types, or a `Person` whose link is
/// an artist's page on MusicBrainz or a music service (a solo artist's card, `music::type_card`).
/// Any other `Person` page is not.
pub(crate) fn music(kind: Option<&str>, uri: &str) -> bool {
    match kind {
        Some("MusicRecording" | "MusicAlbum" | "MusicGroup" | "MusicPlaylist") => true,
        Some("Person") => artist_page(uri),
        _ => false,
    }
}
fn artist_page(uri: &str) -> bool {
    matches!(
        crate::links::musicbrainz::entity_link(uri),
        Some((crate::hubs::MbKind::Artist, ..))
    ) || crate::music::parse(uri).is_some_and(|link| link.level == crate::music::Level::Artist)
}
