# Open Food Facts catalogue fixtures

Real products of Open Food Facts (database ODbL 1.0), read on 2026-12-03:

- `products.csv`: seven lines of the daily CSV export
  (`https://static.openfoodfacts.org/data/en.openfoodfacts.org.products.csv.gz`) with the file's
  own 211 columns: products with a picture, packager codes, labels and categories, one with a
  Nutri-Score, one with a brand and no name, one with neither, one without a picture.
- `brands.json`, `categories.json`, `labels.json`: the entries of the database's taxonomies
  (`https://static.openfoodfacts.org/data/taxonomies/<name>.json`) for the tags these products
  carry, cut to their English and French names, Wikidata items and food codes, plus one entry no
  product names.
- `openfoodfacts_products_1796515200_1796601600.json`: an update. Two product documents of the
  newest delta file of 2026-12-03 (`https://static.openfoodfacts.org/data/delta/`), cut to the
  fields the importer reads; three made from the export's products (the first renamed, the second
  restated unchanged, the third another type of product); and a line that is no document.
