# `openfoodfacts` catalogue: every food product on Open Food Facts

This catalogue imports Open Food Facts' daily export: one [catalogue card](../operations.md#catalogues)
for each food product with a name or a brand (about 3.8 million), with the identifiers the database
gives it. The cards are searchable whether or not anyone shared them. A shared Open Food Facts
product link is built from its card, and the card's barcode key joins the product's links on other
services that key it.

| | |
| --- | --- |
| Catalogue | `openfoodfacts` |
| Reads | `https://static.openfoodfacts.org/data/en.openfoodfacts.org.products.csv.gz` (tab-separated, 1.6 GB) and the taxonomies `brands`, `categories` and `labels` (`/data/taxonomies/<name>.json`, 6 MB together) for a full import; `https://static.openfoodfacts.org/data/delta/index.txt` and the delta files it names (one a day, 20 to 60 MB) for an update |
| Credentials | None |
| Rate | The delta list every 12 hours and each new delta file once; the export once a month |
| Refresh | A delta file a day, as the database publishes them |
| Size | About 3.8 million cards and 8.5 GB of database (2.3 KB a card with its indexes); a full import about 30 minutes at 2,100 records a second, with 0.13 GB of memory (measured on the first tenth of the export) |
| Needs | `http.contact`; nothing under `catalogues.dir` (the files stream; the taxonomies are read into memory) |
| Card type | `Product` |
| Keys | `gtin:…`, `url:…` |
| Credit | `from: "openfoodfacts"`; a link built from a card and a search row of a card carry the database's credit (ODbL) |
| Licence | The database is ODbL 1.0: a link built from a card and a search row of a card carry `© Open Food Facts contributors, ODbL 1.0` |
| Switch | `[catalogues.openfoodfacts] enabled`, on by default |

## What it reads

A full import reads the three taxonomies into memory, then streams the export: the gzip file is
inflated as it downloads, and nothing is written to disk. A line is one product, its fields by the
header's columns. A product whose barcode is no number (at most 24 digits), of another type than
food, or with neither a usable name nor a brand makes no card. The export may hold 8 GiB (80 GiB
of text), a line 4 MiB (a longer one is skipped) and a field 1,024 bytes; a taxonomy 64 MiB. A
file that is no gzip stream or breaks inside, one over its caps, and an export without the columns
`code`, `product_name` and `brands` are refused (`archive`, `size`, `schema`). A delta file named `.gz` that is no gzip stream, and one with
lines but no product document, are refused too. A file URL on another host than
`static.openfoodfacts.org` (and the S3 bucket its export redirects to,
`openfoodfacts-ds.s3.eu-west-3.amazonaws.com`) is not read (`url`). A full import cut off reads
its export again from the start; one taken up when a newer export is out starts over on it, in a
generation of its own, so the cards of products the newer export no longer holds go at its end.

## Cards

| Field | Holds |
| --- | --- |
| `uri` | The product's page, `https://world.openfoodfacts.org/product/<barcode>` (the barcode as the database spells it) |
| `name` | Its English name, else its name, else its brand (as the English export names it) |
| `description` | `<brands> · <quantity> · barcode <barcode>` |
| `fame` | 0.05, plus 0.05 with a picture, plus 0.15 × log10(1 + scans) up to 0.6 |
| `details.card` | What a link built from the card shows: the site name, the facts the `open_food_facts` source shows (`gtin`, `brand`, `quantity`, `nutriscore`) and the front picture (200 pixels, on `images.openfoodfacts.org`) |
| `ids` | Its identifiers elsewhere (kept as data, like every catalogue's `ids`): the barcode as spelled (`barcode`) and as `gtin13`, `gtin14`, `upc_a` and `ean8` where its check digit is valid; the Wikidata items of its brands, categories and labels (`brand_wikidata`, `category_wikidata`, `label_wikidata`, from the taxonomies); its categories' food codes (`ciqual_food_code`, `agribalyse_food_code`); its packagers' approval codes (`packager_code`); and the producer's account on the database (`off_owner`). At most 20 values each |
| `details` | Also `brands`, `brand_owner`, `quantity`, `nutriscore` (a to e), `nova_group` (1 to 4), `countries`, `categories` and `labels` (the database's tags, at most 20 each), `scans` and `modified` |

## Keys and groups

| Key | From |
| --- | --- |
| `gtin:<GTIN-13>` | Its barcode with a valid check digit, as the also-on sources key a product |
| `url:` of its page | The card's own link |

A product page on any of the database's sites and languages (`https://fr.openfoodfacts.org/produit/<barcode>/<name>`)
is a spelling of the card's link, so such a link is built from the card
([shared links](../operations.md#shared-links-a-catalogue-holds)) and shows the same facts as a card
the `open_food_facts` source fetches.

## Updates

Every 12 hours the importer reads the delta list. It reads each delta file (and, when there is
one, the taxonomies first) newer than what the cards hold, oldest first (after a full import, from a day before the export's
time, since the export takes a while to write): each product document in it is written when its card changed, and a
product that is no card now (another type, no name nor brand) has its card removed. A delta holds
no deleted product, so a month after the last full import an update asks for a full import, which
removes the cards of products gone since. When the oldest delta listed starts after what the cards
hold, or a file is missing between two listed ones after the export's time, an update also
asks for a full import. A file of the day before the export's time that was refused is skipped. A file that can't be read as it is is refused once
([a refused dump or file](../operations.md#a-refused-dump-or-file)). The allowed lag is 2 days.

## Sample run

`scripts/catalogue-sample openfoodfacts` reads the first 150 MB of the export (its whole lines,
gzipped again) and the three taxonomies, imports them into a throwaway database, applies the
newest delta file as the update, and then reads the delta list and that file through the
importer's own path ([sample runs](../operations.md#catalogue-sample-runs)).

`pinakesd catalogue import openfoodfacts --from DIR` reads a directory holding `products.csv` (or
`products.csv.gz`) and, if present, `brands.json`, `categories.json` and `labels.json`; with
`--update` it reads the delta files in it (`openfoodfacts_products_<from>_<to>.json[.gz]`).

## Turn it off

`[catalogues.openfoodfacts] enabled = false`: the cards leave search at once, and links built from
them go back to the `open_food_facts` source.
