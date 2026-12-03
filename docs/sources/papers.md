# `papers`: a paper's open copies, PubMed records, preprint and OpenAlex record

This lookup family of [also on](../api.md#also-on) runs on DOI cards and arXiv papers. It adds open
copies, PubMed and PubMed Central records, the arXiv preprint or journal version, the paper's
Hugging Face page, and what OpenAlex says of the work (authors, venue, year, citations, open access).

| | |
| --- | --- |
| Source | `papers`, lookup family with sources `unpaywall`, `ncbi`, `datacite`, `huggingface`, `openalex` |
| Runs on | `unpaywall`, `ncbi`: DOI cards. `datacite`: DOI cards and arXiv papers. `huggingface`: arXiv papers and cards with an `arxiv:` key. `openalex`: DOI cards and arXiv papers |
| Asks | `https://api.unpaywall.org/v2/{DOI}`; the NCBI ID Converter (`https://pmc.ncbi.nlm.nih.gov/tools/idconv/api/v1/articles/`); `https://api.datacite.org/dois`; `https://api.crossref.org/works/{DOI}`; `https://huggingface.co/api/papers/{id}`; `https://api.openalex.org/works/doi:{DOI}` |
| Credentials | None. `unpaywall` and `ncbi` send the operator's email address (`[http] contact`) and find nothing without one; `openalex` sends it as `mailto` when it is set |
| Rate | At most 3 requests per second on `pmc.ncbi.nlm.nih.gov`, 10 on `api.crossref.org` and `api.openalex.org`, and 1.6 on `huggingface.co` (the `huggingface` official source's limit); the shared default of 1 per second applies while it is lower. The other hosts: shared per-host default, 1 request per second (`limits.host_requests_per_second`) |
| Rows live | 30 days; rows expire after twice that |
| Keys | `doi:{DOI}`, `arxiv:{id}`, `pmid:{n}`, `pmcid:PMC{n}`, `openalex:W{n}` |
| Links | Repository copies, arXiv, alphaXiv, PubMed, PubMed Central, DOI, Hugging Face Papers, OpenAlex and the open copy OpenAlex names. None is a `maybe`, and none carries a key |
| Facts | `openalex`: `authors`, `author_count`, `venue`, `year`, `cited_by`, `work_type`, `open_access`, `retracted`. `datacite` (arXiv papers): `authors`, `author_count`, `published` |
| Switch | `[also_on.sources.<id>] enabled` for each of the five sources, on by default |

## What it does

A DOI card is a `doi:` link or a `doi.org` one. arXiv's own DOIs (`10.48550/arXiv.{id}`) are read as
arXiv papers, and any other DOI under `10.48550/` is read by no source here.

An arXiv paper is an `arxiv.org/abs/{id}`, `arxiv.org/pdf/{id}` or `arxiv.org/html/{id}` link (also
on `export.arxiv.org`, with or without `.pdf`), an `alphaxiv.org/abs/{id}` link or an arXiv DOI. Its
`pdf` and `html` links are aliases of its abstract page (the `arxiv` rule in
[Aliases](../api.md#aliases)), so they read as one card. The version (`v2`) is
dropped. The old style (`hep-th/9901001`) and the new style (`2101.00001`) are read.

### `unpaywall`

1. The source asks Unpaywall for the card's DOI. A DOI with a `.` or `..` path segment is not asked.
   Without an operator email address it asks nothing.
2. Each location on a repository becomes a link. The publisher's own page does not.
3. A copy on arXiv or PubMed Central gets its canonical address. Any other link is the copy's
   landing page, else its own address, named after the repository's institution, else its host.
4. The link's `kind` is the version Unpaywall gives it: `submitted`, `accepted` or `published`.

### `ncbi`

1. The source asks the NCBI ID Converter for the card's DOI, with `tool=pinakes` and the operator's
   email address. It asks nothing without an email address, or for a DOI with a comma.
2. The answer must name the same DOI. The card gets its PubMed and PubMed Central pages as links, and
   the keys `pmid:` and `pmcid:`.

### `datacite`

On an arXiv paper:

1. The paper gets the key `arxiv:{id}` and its arXiv and alphaXiv pages as links, whatever the other
   services answer.
2. The source reads arXiv's DataCite record for the paper. When the record names exactly one journal
   version (`IsVersionOf`), the card gets that DOI as a link with `kind` `published`.
3. When the journal's publisher names this paper as its preprint (below), the card also gets the key
   `doi:{journal DOI}`.
4. Facts from the same record: `authors` (the first 10 creators in the record's order, `Given
   Family` when the record has both parts, else its `name`, joined with `, `, at most 512 bytes), `author_count` (all of them) and `published` (the
   day the first version was submitted, `YYYY-MM-DD`, else the record's publication year).
5. While the card holds `published`, the paper's web card (its abstract page, typed `WebPage`,
   `Article` or `CreativeWork`) is a `ScholarlyArticle`. Its name and abstract stay the page's own.
   When the fact goes, the card's next full read types it from its page again.

On a DOI card:

1. The card gets the key `doi:{DOI}`, whatever the other services answer.
2. The source searches DataCite for arXiv records that name the DOI as their journal version. When
   exactly one does, and it names no other journal version, the card gets that paper's arXiv and
   alphaXiv pages as links with `kind` `submitted`. A DOI with a `"` or a `\` is not searched.
3. When the publisher names that paper as its preprint, the card also gets the key `arxiv:{id}`.

The publisher names a preprint in its own Crossref record: a `has-preprint` relation that the
publisher asserted (`asserted-by` `subject`), by arXiv ID or arXiv DOI. The source reads that record
only after DataCite has named a counterpart. A record longer than 1 MiB, and a DOI with a `.` or
`..` path segment, confirm nothing.

### `huggingface`

The source asks the Hugging Face API for the paper's arXiv ID. The card gets its Hugging Face Papers
page as a link only when the answer is for that ID. It also runs on a DOI card that already carries
an `arxiv:` key, from this run or an earlier one.

### `openalex`

1. The source asks OpenAlex for the work with the card's DOI (an arXiv paper: its arXiv DOI,
   `10.48550/arxiv.{id}`), with the operator's email address as
   `mailto` when it is set. A DOI with a `.` or `..` path segment is not asked. A DOI OpenAlex does
   not know (404) gives nothing, and so does an answer longer than 1 MiB (a collaboration paper
   with thousands of authors) or for another DOI: OpenAlex files many arXiv
   preprints under their journal version, which is not the preprint's own work.
2. The answer must name the same DOI and an OpenAlex work ID (`W{n}`). A DOI card gets the key
   `openalex:W{n}` (an OpenAlex catalogue card of the work usually carries the same key; when the
   two name different works, the clash keeps them apart). An arXiv paper gets no `openalex:` key:
   OpenAlex may keep a preprint and its journal version as two works, and two such keys would split
   the group the confirmed `doi:` key joins. Every card gets the work's `openalex.org/W{n}` page as a
   link.
3. Facts: `authors` (the first 10 authors in the work's order, joined with `, `, at most 512
   bytes), `author_count` (all of them), `venue` (the source of its primary location), `year`,
   `cited_by` (citation count), `work_type` (OpenAlex's type, such as `article` or `book-chapter`),
   `open_access` (`gold`, `green`, `hybrid`, `bronze`, `diamond` or `closed`) and `retracted`
   (`true`, only when it is). An arXiv paper gets no `authors` or `author_count` from here:
   `datacite` gives them.
4. When the work is open, its open access URL becomes a link, unless it is the DOI itself. A copy on
   arXiv or PubMed Central gets its canonical address; any other is named after the source of
   OpenAlex's best open location, else its host. When that location is the copy, its version is the
   link's `kind` (`submitted`, `accepted` or `published`).
5. A DOI card the DOI's registry typed `ScholarlyArticle` takes a more exact type from `work_type`:
   `Book` (`book`, `edited-book`, `monograph`), `Chapter` (`book-chapter`, `book-section`,
   `book-part`), `Dataset`, `Thesis` (`dissertation`) or `Report`. Any other type changes nothing.
   When the type changes, the card is read again at once. When the fact goes (the source is off, or
   its rows expire), the card's next full read types it from its registry again.

OpenAlex's data is CC0: nothing is credited.

## Keys, links and facts

| Key | Source | Recorded when |
| --- | --- | --- |
| `doi:{DOI}` | `datacite` | It is the card's own DOI, or the journal DOI of an arXiv paper whose publisher names the paper |
| `arxiv:{id}` | `datacite` | It is the card's own arXiv ID, or the ID of a journal article's preprint whose publisher names the preprint |
| `pmid:{n}`, `pmcid:PMC{n}` | `ncbi` | The ID Converter's record is for the card's DOI |
| `openalex:W{n}` | `openalex` | OpenAlex's record is for the DOI card's DOI (never on an arXiv paper) |

Each key names one object, so a [group](../api.md#groups) holds at most one value of each. The
journal article and its preprint therefore join one group only when the publisher names the preprint.
DataCite records what the arXiv submitter entered, so its claim alone is a link and joins nothing.

Unpaywall matches copies itself, so its answers are links and never keys. [`key=`](../api.md#search) finds the
links that carry a key: `key=arxiv:2302.04668v2` drops the version, and `key=pmcid:` takes the ID
with its `PMC` prefix.

`site` is `arXiv`, `alphaXiv`, `PubMed`, `PubMed Central`, `Hugging Face Papers` or `OpenAlex` only on
a paper's own page on that service.

## Cost

| Source | Requests per card |
| --- | --- |
| `unpaywall`, `ncbi` | One each |
| `datacite` | One to DataCite, and one to Crossref when DataCite names a counterpart |
| `huggingface` | One |
| `openalex` | One |

Answers are cached for `limits.discovery_cache_secs` (an hour by default).

When DataCite or Crossref fails, the card keeps its own key and what else was found, its stored rows
stay, and the run comes back after a failed run's backoff ([operations](../operations.md#runs)). A
failure of Unpaywall, the ID Converter, Hugging Face or OpenAlex fails that source's run, which is
retried.

## Turn it off

Switch off each source on its own:

```toml
[also_on.sources.unpaywall]
enabled = false

[also_on.sources.ncbi]
enabled = false

[also_on.sources.datacite]
enabled = false

[also_on.sources.huggingface]
enabled = false

[also_on.sources.openalex]
enabled = false
```

After the restart, a source's stored keys and links stop showing, and groups leave its keys out.
They are kept until they expire and show again when the source is on. `[sources.huggingface]` is a
separate switch for the official source of the same name.
