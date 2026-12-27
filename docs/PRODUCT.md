# What Pinakes is for

Read this before you design a change or judge one. It lists the rules a change must respect, one line
each. A rule with a link has its reason or its details there. [Product decisions](decisions.md) holds
the reasons, [How Pinakes works](design.md) the behaviour.

## Who it is for

- **Client apps on Pubky** that show a link someone posted, tagged or collected, and search over such
  links. They are the main reader of the API, and what they need decides what gets built.
- **AI agents** that ask the same questions through the guide and the [MCP endpoint](api.md#agents).
- **Operators** who host an instance, large or [small](deployment.md#small-regional-profile), and
  choose its sources and catalogues.

## What it should be best at

1. Say what a link is: a small typed card with the right name, type and image.
2. Know that two links are the same thing, and never claim it when they are not.
3. Find things by text, type, place, time, tag and identifier, fast, whether or not anyone has
   referenced them yet.

When these conflict, a correct card or join comes before a fuller one: a missing link costs a reader
little, a wrong join shows one thing's tags and image on another.

## What it does not do

- It is not the social graph. It keeps which public references a link has, to rank and filter search; who
  follows whom, and a link's full tags and taggers, come from Nexus
  ([why](decisions.md#pinakes-reads-links-nexus-never-does)).
- It does not index Pubky's own posts, profiles and files
  ([why](decisions.md#pubkys-own-social-data-is-never-indexed)).
- It does not crawl the web or watch homeservers
  ([why](decisions.md#nothing-is-watched-a-stored-card-needs-a-reference)).
- It does not get past bot walls, captchas or sign-in pages
  ([why](decisions.md#access-walls-are-never-worked-around)).
- It does not store or proxy images and media: a card holds their URLs
  ([images](design.md#images-embeds-and-credits)).
- It has no accounts, and nobody can edit a card or set its type
  ([why](decisions.md#the-resource-type-is-pinakes-reading)).
- It offers no place search, reverse geocoding or map tiles ([places](design.md#places)).

## Rules for joins

- Only an exact identifier joins two links, from a source that can vouch for it: a hub, a service's own
  record, a registry or an organiser's own calendar. What a page claims about itself is not enough
  ([why](decisions.md#exact-keys-only)).
- A match by title, time or place is a hint (`maybe`, `maybe_same`), never a key or a group. `maybe` is
  a yes or no flag; don't add levels of confidence
  ([why](decisions.md#metadata-matches-are-maybe-never-merged)).
- A group merges nothing: each member keeps its own card, link and references
  ([why](decisions.md#groups-are-hints-not-merges)).
- A join works from both sides: a link learned from one card shows on the other too
  ([why](decisions.md#matching-works-both-ways-and-across-catalogue-noise)).
- When exact data refuses an obvious match, use more exact data. Don't loosen the rule.

## Rules for cards

- One card shape for every type. Fill the schema.org fields; don't add a field for one domain when a
  standard one fits ([why](decisions.md#cards-fill-standard-fields)).
- An image or text from another source than the link comes by exact identifier and carries its credit
  ([why](decisions.md#card-images-come-from-open-sources-by-exact-identifier)).
- A card read from a source's own identifier (`btc:`, `fr:`) names the web page it came from in
  `open_in`, so a reader can open it ([why](decisions.md#an-identifier-card-names-its-web-page)).
- Player and embed addresses are built here, never by clients. A frame does not start playing by
  itself ([why](decisions.md#embeds-come-from-pinakes)).
- A card quotes a person's own words, it does not archive them: they go once the original is confirmed
  gone
  ([why](decisions.md#people-can-take-back-what-they-wrote)).
- Bitcoin amounts are whole base units ([why](decisions.md#bitcoin-amounts-are-integer-base-units)).

## Rules for the API

- Links are the shared identity. Clients combine Pinakes and Nexus by URI, never by ID
  ([IDs and URIs](api.md#ids-and-uris)).
- The link a person wrote stays theirs: Pinakes folds spellings when it reads and never rewrites a
  tag. A client can fold and clean links without asking a Pinakes, from the published
  [spelling vectors](api.md#spelling-vectors) and [identifier pages](api.md#identifier-pages).
- A root listed in the vectors stays a spelling of its card for good. Stored tags depend on it.
- Search is one endpoint; a new filter is a parameter of it
  ([why](decisions.md#search-is-one-endpoint)).
- An answer says what it is: `maybe`, `pending`, `missing`, `blocked` or truncated, rather than
  looking complete.
- The public API needs no key. The only thing a client can store through it is a preview
  ([authentication](api.md#authentication)).

## Rules for sources and operators

- Every official source, also-on source and catalogue is on by default and has its own off switch
  ([why](decisions.md#every-source-is-on-by-default-and-can-be-turned-off)). A source that needs a
  credential does not run without one.
- A source can be removed by deleting its own files and registry lines
  ([how](sources/README.md#removing-a-source)).
- Prefer one good fixed behaviour to a setting
  ([why](decisions.md#one-fixed-behaviour-over-operator-switches)).
- One slow or failing service must not slow the others or empty a card: requests are paced per host and
  address, and a service that is down leaves the last accepted card in place
  ([refresh](design.md#refresh)).
- An operator can take one item down on their instance. It leaves every answer and stays down until
  lifted ([why](decisions.md#an-item-is-taken-down-by-its-address)).
- Values from OpenStreetMap never go into the resource table, and are published as a dump
  ([why](decisions.md#openstreetmap-data-is-published-as-a-dump)).

## Words

Write "external resources" for what Pinakes indexes. The rest of the wording rules are in
[AGENTS.md](../AGENTS.md#conventions).
