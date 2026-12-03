//! Pubky Rooms (chat rooms): a listed room. Members, messages, reactions, bans, mutes, tags and
//! the nickname file are never fetched.
use super::{read, Kind, Object, Profile, Read};
use crate::model::ResourceMeta;
use serde_json::Value;

pub static PROFILE: Profile = Profile {
    namespaces: &["pubky-rooms"],
    kinds: &[Kind {
        path: "rooms/{room}",
        read: room,
        versions: false,
        open_in: &[],
    }],
    facts: &[],
    links_off: Some("rooms.pubky.app does not resolve yet, and the client's address today is a hosting provider's subdomain anyone could take over once the app leaves it; set `open_in` in resolver/pubky_apps/rooms.rs to https://rooms.pubky.app/r/{owner}/{room} when it resolves (with a spelling vector of it in data/spellings.json), then run `pinakesd reextract pubky` and `pinakesd reextract web`"),
};

/// A room: its name and topic. Only a listed (`public`) room has a card; an unlisted one is left
/// out of discovery by its creator.
fn room(_: &Object, v: &Value, doc: &mut ResourceMeta) -> Read {
    if v.get("v").and_then(Value::as_u64) != Some(1)
        || v.get("visibility").and_then(Value::as_str) != Some("public")
    {
        return Read::NoCard;
    }
    let Some(name) = read::text(v, &["name"]) else {
        return Read::NoCard;
    };
    doc.set_type("Conversation");
    doc.name = Some(name);
    doc.description = read::text(v, &["topic"]);
    Read::Card
}
