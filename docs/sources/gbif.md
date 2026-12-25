# GBIF

Pinakes reads taxon, species and occurrence records of the Global Biodiversity Information
Facility from the GBIF API, by the key in the link. No API key is needed. The licence is per
record.

| | |
| --- | --- |
| Source | `gbif`, official source |
| Links | `gbif.org/taxon/{key}` and `gbif.org/species/{key}` with their tabs, `gbif.org/occurrence/{key}` and its `verbatim` tab, with or without a language prefix, and the records' API addresses; roots `gbif:taxon/{key}`, `gbif:species/{key}`, `gbif:occurrence/{key}` |
| Fetches | `GET https://api.gbif.org/v2/taxon/7ddf754f-d193-4cc9-b351-99906754a03b/{key}`, `GET https://api.gbif.org/v1/species/{key}` or `GET https://api.gbif.org/v1/occurrence/{key}` |
| Credentials | None |
| Rate | 1 request per second on `api.gbif.org` |
| Refresh | Daily, as every official card ([refresh](../design.md#refresh)) |
| Card types | `Taxon`, `Observation` |
| Keys | None (facts only); a taxon's Wikidata item joins its page to a group ([below](#keys-and-groups)) |
| Credit | Per record, ending in "via GBIF.org", in `attribution`: an occurrence's rights holder, dataset and licence; the Catalogue of Life or the GBIF Backbone Taxonomy for their taxa |
| Switch | `[sources.gbif] enabled`, on by default |

## Links

Every address of one record is one resource. The roots are `gbif:taxon/{key}`,
`gbif:species/{key}` and `gbif:occurrence/{key}`, and these links are
[aliases](../api.md#aliases) of them:

- `https://www.gbif.org/taxon/{key}` and its tabs `/metrics`, `/verbatim` and `/treatments`;
- `https://www.gbif.org/species/{key}` and its tabs `/metrics`, `/verbatim`, `/literature` and
  `/treatments`;
- `https://www.gbif.org/occurrence/{key}` and `…/verbatim`;
- `https://api.gbif.org/v2/taxon/7ddf754f-d193-4cc9-b351-99906754a03b/{key}`,
  `https://api.gbif.org/v1/species/{key}` and `https://api.gbif.org/v1/occurrence/{key}`.

The gbif.org links count with or without `www.`, and with or without a language prefix such as
`/es/` or `/zh-tw/` (two lower-case letters, optionally a hyphen and two more).

A taxon's key is its key in the Catalogue of Life (dataset `7ddf754f-d193-4cc9-b351-99906754a03b`),
the checklist GBIF's taxon pages show: one to ten upper-case letters and digits, such as `QMKY`,
as written. GBIF knows no lower-case key. The key of a species or an occurrence is a positive
decimal number of up to 19 digits. In a link, leading zeros name the same number, and a root holds
it without them. A `gbif:` root of any other form is `missing` at once and never fetched.

A taxon's page and the numbered species page GBIF redirects to it are two resources, never aliases
of each other. The numbers are records of the older GBIF Backbone Taxonomy, which splits and joins
species differently. They are members of one group when Wikidata names both
([keys and groups](#keys-and-groups)).

Not read here: other taxon pages (such as `/species/{key}/children` and searches), a taxon whose
key holds another character (`BOLD.AAA1234`, a DNA barcode cluster), datasets, other API paths
(such as `/v1/species/{key}/vernacularNames`) and national GBIF portals such as `gbif.es`.

## What it fetches

One request per read: `GET https://api.gbif.org/v2/taxon/{dataset}/{key}` for a taxon, with the
Catalogue of Life's dataset key, `GET https://api.gbif.org/v1/species/{key}` for a species, or
`GET https://api.gbif.org/v1/occurrence/{key}` for an occurrence. A key GBIF doesn't know (404) is
`missing`. An answer for another key is an error, and the read is retried.

## Cards

No card has a description or an image. The `page_url` fact is the record's page,
`https://www.gbif.org/taxon/{key}`, `https://www.gbif.org/species/{key}` or
`https://www.gbif.org/occurrence/{key}`. Because the `gbif:` root is not a web link, the API also
lists that page in `open_in`.

### Taxa and species

A taxon, and a species or any other taxon of a GBIF checklist, is a `Taxon`. It has no place and no
date.

- `site` is "GBIF" and `name` the scientific name with its authorship.
- A synonym is its own record and names its accepted taxon in `accepted_key` (and, on a numbered
  page, `accepted_name`).
- `attribution` is "Catalogue of Life (CC BY 4.0), via GBIF.org" for a taxon's page. A numbered
  page's is "GBIF Backbone Taxonomy (CC BY 4.0), via GBIF.org" for a taxon of the GBIF Backbone
  Taxonomy, and "via GBIF.org" for a taxon of another checklist.
- A taxon's page has no classification, vernacular name or publication: GBIF's record of it names
  its parent only.

### Occurrences

An occurrence, one record of an organism at a place and time, is an `Observation`.

- `site` is "GBIF" and `name` the scientific name it was identified as.
- **Point:** the record's coordinates. The card has no point when the publisher withheld or
  generalized information (`informationWithheld`, `dataGeneralizations`, for example "Coordinate
  uncertainty increased to 27816m"), when the coordinates are uncertain by more than 1,000 meters
  (`coordinateUncertaintyInMeters`), or when GBIF flags geospatial issues (`hasGeospatialIssues`,
  or a zero, invalid or out-of-range coordinate, or one that doesn't match the country).
- **Time:** an occurrence has no `start`. Its record can still be re-identified or withdrawn, so its
  time is a fact and the card keeps being read again. `observed_at` is `eventDate` as a time when it
  is one full date or date-time. GBIF gives a date-time in local time with no offset. The time is
  exact when `eventTime` carries the offset (as records from iNaturalist do); otherwise
  `observed_at` is the date at midnight UTC. A range, or a year or month alone, stays in
  `event_date` only.
- An occurrence published from iNaturalist (its `occurrenceID` is an iNaturalist observation link)
  names that observation's ID in the `inat_observation` fact.
- `attribution` is the rights holder (or else the recorder), the dataset and the licence, then
  "via GBIF.org", for example "ramchop, iNaturalist research-grade observations, CC BY-NC 4.0, via
  GBIF.org". With none of the three, it is "via GBIF.org".

### Facts

| Fact | Meaning |
| --- | --- |
| `canonical_name`, `authorship` | A taxon's name without its authorship, and the authorship |
| `rank`, `taxonomic_status` | For example `SPECIES`, and `ACCEPTED` or `SYNONYM` |
| `kingdom`, `phylum`, `class`, `order`, `family`, `genus` | The classification |
| `vernacular_name` | The common name GBIF gives the taxon |
| `accepted_key`, `accepted_name` | A synonym's accepted taxon |
| `parent_key`, `published_in` | The parent taxon and the original publication |
| `dataset_key` | The checklist or dataset the record belongs to |
| `observed_at` | When it was observed (RFC 3339), for one full date or date-time |
| `event_date` | The occurrence's date as GBIF gives it |
| `basis_of_record`, `occurrence_status` | For example `HUMAN_OBSERVATION`, `PRESENT` |
| `dataset_name`, `publisher` | The dataset's name and the publishing organization's key |
| `recorded_by`, `country_code` | Who recorded it, and where (ISO country code) |
| `taxon_key`, `taxon_rank` | The GBIF taxon it is identified as, and its rank |
| `uncertainty_m` | The coordinate uncertainty, in meters |
| `information_withheld`, `data_generalizations` | What the publisher withheld or generalized |
| `license` | The occurrence's licence, as a short name for a Creative Commons licence (for example `CC BY 4.0`, `CC0 1.0`) or as given |
| `occurrence_id` | The publisher's ID for the occurrence |
| `inat_observation` | The iNaturalist observation this occurrence was published from, by ID |
| `page_url` | The record's page on gbif.org |

## Keys and groups

This source gives none. `inat_observation`, `taxon_key` and `accepted_key` name other objects and
are facts only. The iNaturalist (`inaturalist`) card of the same observation names this occurrence
in its `gbif_occurrence` fact.

A taxon's page and a numbered species page join the [group](../api.md#groups) of the one Wikidata
item that carries their key, through the `wikidata_ids` also-on source: `P10585` and `P14607` for a
taxon, `P846` for a number. So both pages, the item, its Wikipedia articles and its iNaturalist
page are members of one group, each a card of its own.

## Credit

The `attribution` line credits what the record states. An occurrence carries its own licence,
which `license` holds, and its rights holder. A taxon of the Catalogue of Life or of the GBIF
Backbone Taxonomy is credited to that checklist under CC BY 4.0.

## Turn it off

```toml
[sources.gbif]
enabled = false
```

GBIF links then get ordinary web cards, and `gbif:` roots wait until the source is on again.

## Examples

- `https://www.gbif.org/taxon/QMKY` (a taxon: the golden chanterelle)
- `https://www.gbif.org/species/1341976` (a numbered species page: the western honey bee)
- `https://www.gbif.org/occurrence/5938027305` (an observation)
