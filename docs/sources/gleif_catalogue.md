# `gleif` catalogue: every legal entity with a LEI

This catalogue imports GLEIF's golden copy: one [catalogue card](../operations.md#catalogues)
for each legal entity with a Legal Entity Identifier (about 3.5 million), with its level 2
relationships and the identifiers GLEIF maps to LEIs. The cards are searchable whether or not
anyone shared them. A shared gleif.org link of an entity is built from its card, and a
Wikidata item that names the entity's LEI shares its key.

| | |
| --- | --- |
| Catalogue | `gleif` |
| Reads | `https://goldencopy.gleif.org/api/v2/golden-copies/publishes/latest`, then the files it names on `goldencopy.gleif.org`: the level 1 file (`lei2`, CSV in a ZIP archive, 0.5 GB) and the level 2 relationship file (`rr`, 24 MB) for a full import, their delta files for an update; `https://mapping.gleif.org/api/v2/<kind>-lei/latest` and the mapping files it names (BIC, ISIN, MIC, OpenCorporates, QCC; 92 MB together) for a full import |
| Credentials | None |
| Rate | The publication's API every 8 hours; its delta files (a few MB) when the copy is new; the full files and the mapping files once a month |
| Refresh | Three copies a day, as GLEIF publishes them |
| Size | About 3.5 million cards and 9 GB of database (2.6 KB a card with its indexes); a full import about 21 minutes at 2,800 records a second, with 0.5 GB of memory (measured on the first 1.07 million records) |
| Needs | `http.contact`; nothing under `catalogues.dir` (the files stream; a mapping file is read into memory) |
| Card type | `Organization` |
| Keys | `lei:…`, `url:…` |
| Credit | `from: "gleif"`; the card's link is the entity's gleif.org page (root `lei:<LEI>`) |
| Licence | GLEIF's golden copy and mapping files are CC0: nothing to show |
| Switch | `[catalogues.gleif] enabled`, on by default |

## What it reads

A full import reads the level 2 relationship file and the five mapping files into memory, then
streams the level 1 file: the CSV file inside the ZIP archive is inflated as it downloads, and
nothing is written to disk. Records whose registration is `ANNULLED` or `DUPLICATE` are no
entities and make no card. The archive may hold 4 GiB and its CSV file 40 GiB, one file at most
50 million records, a field 2,048 bytes and a record 400 fields; a mapping file is read whole
within 256 MiB (their server names no length). An archive that is not a ZIP archive of a CSV file
or breaks inside, one over its caps, and a file without the columns read are refused (`archive`,
`size`, `schema`). A file URL the API names on another host than GLEIF's is not read (`url`).
GLEIF publishes no checksum of its files: their integrity rests on TLS and the deflate stream.
A full import cut off reads its copy again from the start; one taken up when a newer copy is out
starts over on it, in a generation of its own, so the cards of entities the newer copy no longer
holds go at its end.

## Cards

| Field | Holds |
| --- | --- |
| `uri` | `lei:<LEI>` (its page `https://www.gleif.org/lei/<LEI>`) |
| `name`, `other_names` | Its legal name; its other and transliterated names |
| `description` | `LEI <LEI> · <city>, <country> · <entity status>`, as the [`gleif` source](gleif.md) writes it |
| `fame` | 0.1, plus 0.3 with an ISIN and 0.2 with a BIC or MIC; half that for an entity not active or a registration not `ISSUED` |
| `details.card` | What a link built from the card shows: the site name, the facts the `gleif` source shows (`lei`, `jurisdiction`, `legal_form`, `entity_status`, `registration_status`, `registered_as`, `registered_at`, `bic`, `opencorporates`, `last_update`, `page_url`) and the legal address |
| `ids` | Its identifiers elsewhere (kept as data, like every catalogue's `ids`): `registration_authority_id` and `registration_authority_entity_id` (the register that holds it and its number there), `validation_authority_id` and `validation_authority_entity_id` when another, `other_validation_authority_id` and `other_validation_authority_entity_id` (up to five other registers), and from the mapping files `bic`, `isin` (the first 32, sorted; `details.isin_count` counts them all), `mic`, `opencorporates_id` and `qcc` |
| `details.relations` | Its active level 2 relationships by GLEIF's type: `IS_DIRECTLY_CONSOLIDATED_BY`, `IS_ULTIMATELY_CONSOLIDATED_BY`, `IS_INTERNATIONAL_BRANCH_OF`, `IS_FUND-MANAGED_BY`, `IS_SUBFUND_OF`, `IS_FEEDER_TO` (the parent LEIs) |
| `details` | Also `legal_region`, `headquarters`, `category`, `sub_category`, `created`, `expired`, `expiration_reason`, `initial_registration`, `next_renewal`, `managing_lou`, `validation_sources`, `conformity`, `associated` and `successors` |

GLEIF's records have no website.

## Keys and groups

| Key | From |
| --- | --- |
| `lei:<LEI>` | Its LEI; a [Wikidata](wikidata_catalogue.md) card holds the same key for an item's LEI (P1278) |
| `url:` of `lei:<LEI>` | The card's own link |

A gleif.org page (`https://www.gleif.org/lei/<LEI>`, `https://api.gleif.org/api/v1/lei-records/<LEI>`)
and `lei:<LEI>` in any letter case are spellings of the root `lei:<LEI>`, so such a link is built
from the card ([shared links](../operations.md#shared-links-a-catalogue-holds)) and shows the same
facts as a card the `gleif` source fetches.

## Updates

Every 8 hours the importer asks the API for the newest copy. When it is new, it reads the
delta files that cover the time since the copy read last: the last day's, the last week's or the
last month's (GLEIF's `LastDay`, `LastWeek`, `LastMonth`). Each record they hold is written when
its card changed; one now annulled or a duplicate has its card removed; an entity whose
relationships alone changed gets them on its stored card. What a delta does not hold (the mapped
identifiers, the relationship types it does not name) stays as the stored card has it. A gap
longer than a month, and a month since the last full import, ask for a full import, which also
reads the mapping files again. A copy whose files can't be read as they are is refused once
([a refused dump or file](../operations.md#a-refused-dump-or-file)). The allowed lag is 2 days.

## Sample run

`scripts/catalogue-sample gleif` reads the first 150 MB of the newest level 1 archive (its whole
records, zipped again), the relationship file and the mapping files, imports them into a
throwaway database, applies the copy's real day delta files as the update, and then reads the
API and the day's delta through the importer's own path
([sample runs](../operations.md#catalogue-sample-runs)).

`pinakesd catalogue import gleif --from DIR` reads a directory holding `lei2.csv` (or
`lei2.csv.zip`) and, if present, `rr` and the mapping files `bic`, `isin`, `mic`, `oc` and `qcc`
(`.csv`, `.csv.zip` or `.zip`); with `--update` it reads its `lei2` and `rr` as delta files.

## Turn it off

`[catalogues.gleif] enabled = false`: the cards leave search at once, and links built from them
go back to the `gleif` source.
