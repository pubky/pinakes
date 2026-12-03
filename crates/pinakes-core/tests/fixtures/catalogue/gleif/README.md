# GLEIF catalogue fixtures

Real records of GLEIF's golden copy and mapping files (CC0), read on 2026-12-03:

- `lei2.csv`: ten records of the level 1 golden copy of 2026-12-03 00:00
  (`https://goldencopy.gleif.org/api/v2/golden-copies/publishes/latest`, `lei2` full file, CSV),
  with the file's own 338 columns: entities with BIC, ISIN, MIC, OpenCorporates and QCC
  mappings, two parent/child pairs, a lapsed record, a duplicate and an annulled one.
- `rr.csv`: the level 2 relationship records of the golden copy whose child is one of them.
- `bic.csv`, `isin.csv`, `mic.csv`, `oc.csv`, `qcc.csv`: the rows of GLEIF's mapping files
  (`https://mapping.gleif.org/api/v2/<kind>-lei/latest`, files of 2026-11-16 to 2026-12-02) of
  those LEIs (at most 120 per LEI).
- `lei2-delta.csv` and `rr-delta.csv`: an update made from them: one record renamed, one
  annulled, one entity of the same golden copy added; one relationship ended (its child's record
  unchanged) and one fund manager added.
