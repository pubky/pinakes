//! Signed cursors.
use super::*;

/// A cursor of `payload`, signed with the daemon's cursor key: the MAC, then the payload, as
/// unpadded URL-safe base64. Every signed cursor (search, collections, occurrences) is made
/// here and read by [`open`].
pub(super) fn seal(payload: &[u8], key: &SimpleHmac<blake3::Hasher>) -> String {
    let mut mac = key.clone();
    mac.update(payload);
    let mut signed = mac.finalize().into_bytes().to_vec();
    signed.extend_from_slice(payload);
    URL_SAFE_NO_PAD.encode(signed)
}
/// The payload of a cursor of at most `max` bytes that [`seal`] made with this key; `None` for
/// anything else.
pub(super) fn open(cursor: &str, max: usize, key: &SimpleHmac<blake3::Hasher>) -> Option<Vec<u8>> {
    if cursor.len() > max {
        return None;
    }
    let signed = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    if signed.len() <= 32 {
        return None;
    }
    let (tag, payload) = signed.split_at(32);
    let mut mac = key.clone();
    mac.update(payload);
    // RustCrypto's verify_slice compares the complete MAC in constant time.
    mac.verify_slice(tag).ok()?;
    Some(payload.to_vec())
}
