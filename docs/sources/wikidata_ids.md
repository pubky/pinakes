# `wikidata_ids`: a link read back to its Wikidata item by an identifier

This source runs on links that are some service's page for one of Wikidata's identifiers: a GBIF
species, an X account, a YouTube handle, a MyAnimeList entry, a Debian package, and thousands
more. It finds the one Wikidata item that
carries the identifier and gives the link that item's key, so the link joins the
[group](../api.md#groups) of every other link of that item: its Wikipedia articles, its Wikidata
item link, its pages on other services. Each link stays its own card with its own tags; the
group's other links show in its [also on](../api.md#also-on) list, and a client shows their tags
next to its own. The source adds no link of its own, and no other source starts from its key (to
derive a link, such as the item's OpenStreetMap object, or to fill the card): a link gains no
row from an identifier nobody shared.

| | |
| --- | --- |
| Source | `wikidata_ids`, also-on source |
| Runs on | Links on a host of an identifier property's formatter URL whose path or query gives back a value, and roots whose web page is one (`gbif:species/…`, `gbif:taxon/…`) |
| Asks | Wikidata: `GET https://www.wikidata.org/w/api.php?action=query&list=search&srsearch=haswbstatement:{P}={value}`, then the items it finds (`wbgetentities`) |
| Credentials | None |
| Rate | 200 requests a minute on `www.wikidata.org` |
| Rows live | 30 days; rows expire after 60 |
| Keys | `wikidata:Q…` |
| Links | None |
| Facts | None |
| Switch | `[also_on.sources.wikidata_ids] enabled`, on by default |

## What it does

The properties are pinned in `data/wikidata-id-properties.json`
([data](../../data/README.md)): every Wikidata property of datatype `external-id` with a
distinct-values constraint (one value names one item) and a formatter URL (`P1630`, the page of a
value). A link is read back through each formatter URL on its host (`www.` and the scheme never
matter): the part of the path, or the query parameter, where the formatter has `$1`. A path
formatter reads only the very page it makes of the value (a trailing `/` aside): a link with a
query or a fragment is no reading (`facebook.com/profile.php?id=…` is no page of `profile.php`),
and neither is one with more path after the value, for a property whose values hold no `/`. A value with
a `/` counts only for a property whose format constraint writes one (an X post,
`x.com/{account}/status/{id}`, is no account). At most three readings of one link are looked up,
the lowest property number first.

GBIF's taxon pages (`gbif.org/taxon/{key}`) are read through two properties: `P14607`, GBIF's own,
and `P10585`, the Catalogue of Life ID, because GBIF's keys are Catalogue of Life keys and few
items have `P14607`. Wikidata names no gbif.org address for `P10585`, so the source adds it to the
table (`MORE_PAGES`). When the two name different items, the page joins neither, as for any link.

For each reading the source asks Wikidata's search for the items with that statement and reads
them back. The link takes the item's key only when:

- exactly one item carries the value (two or more: none, and nothing else is read);
- that item's best-rank values of the property are this value alone (an item with two accounts
  or two IDs on the service spans more than the page);
- every reading of the link that finds an item names that same item (a reading no item
  carries is skipped).

Properties whose links another source reads by its own rules are left to it: the places, apps
and games lookups' properties, the films, books and podcasts tables, the music services (`wikidata`),
a paper's DOI, arXiv, PubMed, PubMed Central and OpenAlex IDs, and every property on MusicBrainz, Wikidata,
Wikipedia, OpenStreetMap and `doi.org` hosts. A link that another source already keyed to a
Wikidata item (its service's own record, such as a ROR institution or a Met object: `own_ids`) is
left to that source.

## Keys and groups

The key `wikidata:{Q-id}` joins the link as any key does: both ways and through every link with
the same key, at most one item per group, within `groups.max_members`. A link another source
has already keyed to an item is left to it (above); only when a source that runs later (the
packages, games and places lookups) keys a different item in the same run does the link hold
both keys, and it then joins neither group until its next run, where this source stands down.

The table is updated with `scripts/wikidata-id-properties`; a link read before keeps its key
until its rows expire. Links already known take the source on their next also-on run, or at once
with `pinakesd reextract also-on`.
