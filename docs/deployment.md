# Deployment

This page covers the services, storage and network around `pinakesd` in production: the
container image, how CI builds and publishes it, what else to host, and what to check after
deployment. Configuration names come from [`pinakes.example.toml`](../pinakes.example.toml).
[API keys](api-keys.md) covers credentials, and [operations](operations.md) covers every setting
and procedure.

## Container

The [Dockerfile](../Dockerfile) builds the release `pinakesd` binary in the `rust:1.100.0-slim-bookworm` image
for the platform being built, then copies it into a `debian:bookworm-slim` runtime image.

| Property | Value |
| --- | --- |
| User | UID/GID `10001:10001` (`pinakes`), no shell |
| Packages | CA certificates and `libgcc-s1` only; no PostgreSQL client and no `curl` |
| Exposed port | `8090` only |
| Working directory | `/var/lib/pinakes` |
| Entry point | `/usr/local/bin/pinakesd` |
| Health check | `pinakesd healthcheck` every 30 seconds (timeout 10 s, start period 60 s, 3 retries) |
| Configuration and credentials | None; you mount them |

The image sets five settings as environment variables:

| Variable | Value |
| --- | --- |
| `PINAKES__LISTEN` | `0.0.0.0:8090` |
| `PINAKES__ADMIN_LISTEN` | `127.0.0.1:9090` |
| `PINAKES__OSM__DUMP_DIR` | `/var/lib/pinakes/dumps` |
| `PINAKES__CATALOGUES__DIR` | `/var/lib/pinakes/catalogues` |
| `PINAKES__SEARCH__INDEX_DIR` | `/var/lib/pinakes/search-index` |

The environment wins over the TOML file, so `listen`, `admin_listen`, `osm.dump_dir`,
`catalogues.dir` and `search.index_dir` in a mounted TOML file have no effect. To change one, pass the variable, such as
`--env PINAKES__LISTEN=…`.

### Build the image

On a machine with Docker and enough build space, build and check the image:

```sh
docker build --pull --tag pinakes:local .
docker run --rm pinakes:local --help
```

### Prepare the configuration

1. Copy a configuration to a path the container can mount: [`deploy/staging.toml`](../deploy/staging.toml)
   or [`deploy/production.toml`](../deploy/production.toml) ([staging and
   production](#staging-and-production)), or `pinakes.example.toml`. In the example, set `nexus_url`
   (and `osm.nominatim_url` if you don't use the public Nominatim), and switch off the sources you
   don't use.
2. Create the environment file from [`.env.example`](../.env.example), readable only by its owner
   (`chmod 600`). Set `PINAKES__DATABASE_URL`, `PINAKES__ADMIN_TOKEN`, `PINAKES__HTTP__CONTACT` and
   any provider credentials there.

The daemon reads `PINAKES__DATABASE_URL`. `DATABASE_URL` alone is a setting of the test tools.

Inside the container, loopback is the container itself. Use names the container can reach for
PostgreSQL, Nexus and Nominatim.

### Run the container

Set `PINAKES_IMAGE` to a published version or digest, or to `pinakes:local` for a local build.
The commands start the daemon with a read-only root file system, named volumes for the ODbL dump,
the catalogue files and the text index, and the public port published on the host's loopback only:

```sh
PINAKES_IMAGE=ghcr.io/pubky/pinakes:v0.3.1
docker pull "$PINAKES_IMAGE"
for v in pinakes-dumps pinakes-catalogues pinakes-search-index; do docker volume create "$v"; done
docker run --detach --name pinakes --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --tmpfs /tmp:rw,noexec,nosuid,size=64m \
  --publish 127.0.0.1:8090:8090 \
  --env-file /absolute/path/pinakes.env \
  --mount type=bind,source=/absolute/path/pinakes.toml,target=/etc/pinakes/pinakes.toml,readonly \
  --mount type=volume,source=pinakes-dumps,target=/var/lib/pinakes/dumps \
  --mount type=volume,source=pinakes-catalogues,target=/var/lib/pinakes/catalogues \
  --mount type=volume,source=pinakes-search-index,target=/var/lib/pinakes/search-index \
  "$PINAKES_IMAGE" --config /etc/pinakes/pinakes.toml
curl --fail http://127.0.0.1:8090/v1/info
curl --fail 'http://127.0.0.1:8090/v1/search?limit=1'
```

UID 10001 must be able to read the mounted configuration file. A new named volume takes the
ownership of the image's dump directory. For an existing volume or a bind mount, give UID/GID
`10001:10001` write access before you start the container. Keep the dump volume across
container replacements and back it up. The daemon writes the dump through its own database
connection, so the image needs no PostgreSQL client. Run database backups from a separate
PostgreSQL client that matches the server's major version.

### Health

The image's health check runs `pinakesd healthcheck`, which asks `GET /healthz` on the admin
listener (on loopback inside the container; no token needed). It is healthy when the database
answers `SELECT 1` within a second and no background task has ended. To see the status:

```sh
docker inspect --format '{{.State.Health.Status}}' pinakes
```

### Run commands with the image

Put a TLS proxy in front of the published public port. The admin port 9090 stays on loopback
inside the container: don't publish it, and don't use host networking to reach it. To scrape it
from elsewhere, see [network and secrets](#network-and-secrets).

One daemon owns one database. Stop the old container before you start its replacement.

To run a command, put it after the image name, with the same mounts and environment file:

- `--config /etc/pinakes/pinakes.toml --migrate`
- `--config /etc/pinakes/pinakes.toml reextract all`, with the daemon stopped
- `--config /etc/pinakes/pinakes.toml reindex`, with the daemon stopped
- `--config /etc/pinakes/pinakes.toml catalogue status`, beside the daemon
- `--config /etc/pinakes/pinakes.toml catalogue import <name>`, with the catalogue off in the
  running daemon (or the daemon stopped)

## CI and image publishing

[CI](../.github/workflows/ci.yml) runs on pull requests, on pushes to `main` and on tags that
match `v*.*.*`. Rust is 1.100.0 in CI, in the image build and in `rust-toolchain.toml`.

| Job | What it does |
| --- | --- |
| `Full test gate and mock e2e` | Sets up a disposable PostgreSQL 16 cluster with PostGIS (`scripts/ci/setup-postgres`; it fails below PostGIS 3.4). Runs the workflow contracts (`scripts/ci/test_contracts.py`), then `scripts/ci/check`: actionlint, Hadolint, ShellCheck and a whitespace check of the change against `main`. Then runs `scripts/test`, `scripts/e2e --mock` and `scripts/ci/deny`: cargo-deny checks the locked crates against [`deny.toml`](../deny.toml) (RustSec advisories, yanked versions, licences and sources). It reads the live RustSec database, so a newly published advisory fails the job, with no change to the repository, until the crate is updated or `deny.toml` ignores the advisory with a reason. |
| `Build and smoke image (amd64)`, `(arm64)` | Builds the image natively on `ubuntu-24.04` and `ubuntu-24.04-arm` without logging in to a registry, and runs `scripts/ci/container-smoke` against a real database. |
| `Publish platform (amd64)`, `(arm64)` | Tags only. Builds, pushes and smoke-tests one platform image ([publishing](#how-a-tag-is-published)). |
| `Publish multiarch manifest` | Tags only. Combines the two tested platform images and sets the release tags. |

A second workflow, [PostgreSQL versions](../.github/workflows/postgres-versions.yml), runs the same
`scripts/test` and `scripts/e2e --mock` on PostgreSQL 17 and 18 (jobs `Full test gate and mock e2e
on PostgreSQL 17` and `... 18`; `setup-postgres` takes the major from `PINAKES_POSTGRES`). It runs
every Monday, by hand (`workflow_dispatch`), and on pull requests that change `migrations/`, its
own file or `scripts/ci/setup-postgres`. It is not a required check: a change that breaks 17 or 18
outside `migrations/` shows up in the weekly run, so check its latest run before tagging a release.

`scripts/ci/container-smoke` starts the release daemon and checks that `/v1/info` and
`/v1/search?limit=1` answer, the ODbL dump downloads, the process runs as UID 10001, the health
check passes, the image exposes only port 8090, port 9090 is bound to loopback only, and the
licence notices are in `/usr/share/doc/pinakes/`. It mounts the three volumes of
[Run the container](#run-the-container) and fails when the text index is not built in its volume,
when a catalogue import (OpenStreetMap's Liechtenstein, a few megabytes) can't write to its own or
fails for another reason in the image, or when the daemon logs an error. A download site that doesn't answer doesn't fail it. It needs no
test identity.

The image ships `/usr/share/doc/pinakes/`: Pinakes' `LICENSE`, the licences of the data sets built
into the binary, and `THIRD-PARTY-NOTICES`, written at build time from the locked crates linked
into `pinakesd` (`scripts/third-party-notices`).

Pull request and `main` runs of this workflow don't log in to a registry, and their token can't
write packages: only the two publishing jobs ask for `packages: write`. The workflow creates no
Git tags, releases or deployments.

### How a tag is published

Only a pushed, valid `v`-prefixed SemVer tag of at most 128 characters publishes, and only when it
names the version in the tagged commit's `Cargo.toml` (`v1.2.3` for `version = "1.2.3"`;
`scripts/ci/release-tag`). Any other tag fails the publishing job before it logs in:

| Git tag | Image tags under `ghcr.io/pubky/pinakes` |
| --- | --- |
| `v1.2.3` | `v1.2.3`, the full commit SHA, `latest` |
| `v1.2.3-rc.1` | `v1.2.3-rc.1`, the full commit SHA; `latest` is unchanged |
| `v1.2.3+build.9` | `v1.2.3_build.9`, the full commit SHA, `latest` |

The underscore keeps build metadata apart from a prerelease name. `latest` follows the last
stable tag that was published, not the highest version number. Deploy an immutable version or
digest.

The publishing jobs run after both test jobs pass:

1. Each job checks the tag, then checks that `main` itself pointed to the tagged commit on its
   first-parent line (`scripts/ci/release-on-main`). A tag on a feature branch, or on a commit
   that reached `main` only inside a merged branch, publishes nothing. The check peels the
   pushed SHA to its commit (`git rev-parse "$GITHUB_SHA^{commit}"`) and requires the checked-out
   tree to be that commit. For an annotated tag, such as the signed one below, the commit-named
   image tags still name the commit and never the tag object.
2. Each platform job sets up its database before it logs in to the GitHub Container Registry
   (`ghcr.io`), so no registry credential is on disk during package installs.
3. Each platform job builds its image with the org's
   `build_and_push` action (`pubky/ci-workflows`, pinned to a commit in `.github/workflows/ci.yml`)
   and pushes it as `<full-commit-SHA>-<run-ID>-amd64` or `<full-commit-SHA>-<run-ID>-arm64`. The Dockerfile builds inside each platform's Rust image and ignores the action's `TARGETARCH` build argument.
   The action's `latest` and `sha_tag` inputs are `false`, so platform jobs never write the shared
   tags.
4. Each platform job pulls the image it pushed and runs `scripts/ci/container-smoke` on it: the
   pushed bytes come from a separate build from the one the test job checked.
5. The manifest job (`scripts/ci/publish-manifest`) checks that the combined manifest holds
   `linux/amd64` and `linux/arm64`, then sets the version tag, the full-SHA tag and, for a stable
   version, `latest`. The combined manifest carries the `org.opencontainers.image.source`
   annotation, and each platform image the same label from the `Dockerfile`, so the package links
   to this repository.

The per-platform tags belong to one workflow run. Two tags on the same commit start two runs, and
neither can replace the bytes the other tested. A re-run of a failed job keeps the run ID, so it
replaces and tests its own tag again before the manifest job reads it. A failed smoke test leaves
its run's tag in the registry, never promoted.

The `main` check runs from the tagged commit's own workflow, so it stops mistaken tags, not
someone who can push tags or branches. `GITHUB_TOKEN` is not limited to a ref or an Environment:
anyone with write access to the repository can push a branch whose workflow asks for
`packages: write` and writes to `ghcr.io/pubky/pinakes`, release tags included. Pull requests
from forks get a read-only token. Keep write access to release maintainers; the repository
settings below cover tags and `main`.

### Repository settings for publishing

Owner prerequisites, not set by this repository's files:

- A branch protection rule or ruleset on `main` with these required status checks, without bypass:
  `Full test gate and mock e2e`, `Build and smoke image (amd64)` and
  `Build and smoke image (arm64)`. Then every state on `main`'s first-parent line passed them, as
  `scripts/ci/release-on-main` assumes. The `PostgreSQL versions` jobs are not on that list.
- A tag ruleset for `refs/tags/v*` that lets only release maintainers create, update or delete
  those tags.
- Optionally, a `release` Environment limited to `v*` tags, with required reviewers if you want
  them, as an approval step for the publishing jobs. It holds no credential, so it doesn't stop
  another workflow from writing packages. Create it with its rules first, then add
  `environment: release` to the `publish` and `manifest` jobs: naming an Environment in the
  workflow creates it with no protection rules.
  `scripts/ci/test_contracts.py` refuses an `environment:`, so change that contract in the same
  commit.
- The organization's package settings (Settings, Packages, Package creation) let members create
  public container packages.
- After the first release, the package `ghcr.io/pubky/pinakes` is public (package settings,
  Change visibility). While it is private, `docker pull` without a login fails. An organization
  owner or a package admin can change it.
- No package named `ghcr.io/pubky/pinakes` exists before the first release, or it gives this
  repository write access (package settings, Manage Actions access). A package first pushed by
  hand or with a personal token, even one linked by the image's source label, doesn't give this
  repository's workflows write access, and the first publish fails with 403.

Publishing needs no stored secret. The two publishing jobs log in to `ghcr.io` with the run's own
`GITHUB_TOKEN`, which only they get with `packages: write`. A workflow that creates the package
with that token links it to this repository and gives the repository admin access to it, so later
releases can push new versions.

### Release a version

First update the workspace version (a tag that names another version publishes nothing), complete
review and CI on that commit, and check the repository settings above. These commands create and
push the signed tag; they don't deploy the image:

```sh
VERSION=v0.3.1
git tag -s "$VERSION" -m "Pinakes $VERSION"
git push origin "refs/tags/$VERSION"
# After the publish jobs succeed, check that the manifest holds both platforms.
docker buildx imagetools inspect "ghcr.io/pubky/pinakes:$VERSION"
```

## What to host

| Service | What Pinakes uses it for | Requirements |
| --- | --- | --- |
| `pinakesd` | The public API and a separate private admin listener | One daemon per database; the instance lock enforces it. Request budgets are per process: several instances behind one address share the services' limits. Load-test your own mix of links for sizing. |
| PostgreSQL 16, 17 or 18 (all tested in CI: 16 on every change, 17 and 18 weekly and on schema changes) | Documents, references, queues, groups and the change journal | PostGIS 3.4 or newer and `pg_trgm`. Size it from the [storage model](#storage-model). |
| Nominatim | Venue geocoding and OpenStreetMap place details (`osm.nominatim_url`) | The public instance, a self-hosted or a hosted one ([Nominatim](#nominatim)). For hardware, see [Nominatim's installation guide](https://nominatim.org/release-docs/5.2/admin/Installation/). |
| Nexus | The reference feed and social and reach reads (`nexus_url`) | A Nexus that serves the `/v1` routes Pinakes reads ([README](../README.md)). It is a fixed, trusted upstream; optional authorization comes from the environment. |
| Dump directory | `osm.dump_dir`, served at `/v1/dumps/osm_place.ndjson.gz` | Persistent and writable, with room for two copies of the file ([ODbL dump](operations.md#odbl-dump)). A CDN can cache the file by its `ETag`. |
| Catalogue directory | `catalogues.dir`: downloads and temporary files of catalogue imports, one directory per catalogue | Writable by UID 10001, with room for the largest large import and the runs beside it ([catalogues](#catalogues)). It need not be backed up. |
| Text index directory | `search.index_dir`: the index text searches read ([text index](operations.md#text-index)) | Local disk, writable by UID 10001, with room for two copies during `reindex` (about 0.7 KB per searchable unit on the development data, and 360-380 B per catalogue card on the real cards of the [small regional profile](#small-regional-profile)). Derived data: a missing index is rebuilt from the database at start, so a volume only saves that rebuild. |
| Prometheus and Alertmanager | Scraping the admin `/metrics` and evaluating the supplied alerts | A private scrape path. [ops/README.md](../ops/README.md) has the rules and a Grafana dashboard. |
| MusicBrainz mirror (optional) | Music lookups, at `[also_on.sources.musicbrainz] base_url` | Optional. The mirror's host gets the shared per-host pace, and a mirror on a private address is refused ([operations](operations.md#also-on)). See the [MusicBrainz Server documentation](https://musicbrainz.org/doc/MusicBrainz_Server). |

Pinakes calls no place search, autocomplete or map tile service. Clients that need them, such as
[Photon](https://github.com/komoot/photon) for place type-ahead or
[Protomaps PMTiles](https://docs.protomaps.com/deploy/) for map tiles, call them directly.

## Nominatim

Pinakes geocodes venues and reads OpenStreetMap place details from one Nominatim, at
`osm.nominatim_url`. There is no other geocoding provider and no failover. Use one of these:

- **The public Nominatim,** `https://nominatim.openstreetmap.org`, the default, at
  `osm.requests_per_second = 0.5` (the default; the public instance allows at most one request a
  second) and with `[http] contact` set, so that its requests name the operator. It suits an
  instance with the OpenStreetMap catalogue on: a linked OpenStreetMap place that the catalogue
  holds is read from its card, and Nominatim is not asked. Nominatim is still asked for places the
  catalogue doesn't hold, such as places outside an imported region, and for event venues given
  as an address. The two configurations in [staging and production](#staging-and-production) use
  it.
- **A self-hosted Nominatim.** Its URL carries no secret and can stay in the TOML file.
- **A hosted Nominatim,** such as [Geofabrik's](https://geofabrik.de/data/geocoding.html). Its
  URL may carry the account's key, so treat the whole URL as a secret: set it as
  `PINAKES__OSM__NOMINATIM_URL` in the environment file, never in the TOML file. The key must be
  part of the URL's path; a URL with user info, a query or a fragment is refused at startup.
  Pinakes logs a request by its path below the base alone (`lookup`, `search`), shows the URL as
  `[REDACTED]` in debug output and serialization, and never shows it in `/v1/info`. Set
  `osm.requests_per_second` to the plan's allowance.

To move from the public Nominatim to a hosted or self-hosted one, set its URL (for a hosted one,
`PINAKES__OSM__NOMINATIM_URL` in the environment file) and `osm.requests_per_second`, then restart
the daemon ([operations](operations.md#nominatim-and-nexus)).

## Storage model

Each environment keeps its own database, admin token and secrets. Staging and production can
share read-only self-hosted services, such as Nominatim or a MusicBrainz mirror. Budget staging
traffic so that it cannot use up production's share of a provider's limits or a shared service's
capacity.

### Measured baseline

On 2026-11-02, the public production Nexus graph had **225 `Resource` targets with 1,198 incoming
`TAGGED` edges**. Tags on `Post` or `User` targets are not tags on external links. These counts
are a sizing input; a given Pinakes database does not hold the same rows as the graph. Replies,
embeds, collections, app resources and previews also add to storage.

A running instance, measured separately, had:

| Measure | Value |
| --- | --- |
| Rows in `resource` | 1,725 |
| Rows in `reference` | 6,221 |
| Database size (`pg_database_size`) | 65,133,591 bytes |
| User tables and their indexes, without PostGIS's fixed `spatial_ref_sys` | 47,046,656 bytes |
| Custom-format `pg_dump --no-owner --no-acl` | 2,458,465 bytes |

This sample includes queues, groups, occurrences, the change journal, the OSM cache and indexes.
It is not a per-card JSON size.

### Estimate

The table below is an estimate in decimal units. It assumes:

- 30 KB per resource, references included, at the measured mix, plus 20 MB fixed overhead;
- tag counts scale with the graph snapshot and are not charged a second time;
- provisioning of 1.5 times the estimated database size, plus a 3 GB floor for WAL;
- compressed backups of 10–30% of the database size, above the sample's compression.

| Scale | External links | Tags on those links | Estimated database | Data and WAL to provision | Compressed backup |
| --- | --- | --- | --- | --- | --- |
| Baseline | 225 | 1,198 | ~27 MB | ~3 GB | ~3–8 MB |
| 100× | 22,500 | 119,800 | ~695 MB | ~4 GB | ~70–210 MB |
| 100,000× | 22.5 million | 119.8 million | ~675 GB | ~1.02 TB | ~68–203 GB |

Longer change journals, larger documents, resources with many references, table bloat,
replication slots and WAL retention can dominate. At large scale, measure them instead of
extrapolating from this sample.

### Measure your own instance

These queries show no credentials:

```sql
SELECT pg_database_size(current_database());
SELECT count(*) FROM resource;
SELECT count(*) FROM reference;
SELECT sum(pg_total_relation_size(relid))
FROM pg_stat_user_tables WHERE relname <> 'spatial_ref_sys';
```

To count the graph again, count `MATCH ()-[t:TAGGED]->(x:Resource)` and return `count(t)` and
`count(DISTINCT x)`. Don't count every tag in the network as a reference to an external resource.

### Catalogue cards

A catalogue card takes 1.2-4 KB in PostgreSQL with its indexes, depending on the catalogue (2.1 KB
on average over the [small regional profile](#small-regional-profile)'s 1.3 million cards).
Every catalogue is on by default; switch off the ones you don't want
([operations](operations.md#catalogue-sections)). A small instance takes a part:
`catalogues.osm.region` for one region of OpenStreetMap, `catalogues.wikidata.limit` and
`catalogues.musicbrainz.limit` for the best known items of those.

### Backups

Back up off-host and test your restores. Dump the whole database, not only `resource`: operator
curation (`group_override`), what was taken down (the `suppression` tables) and the change journal
(`resource_change`) cannot be rebuilt from a
Nexus replay. Budget backup retention apart from the database itself.

## Catalogues

Each catalogue's importer follows these ([importer rules](operations.md#importer-rules)):

- **Free disk.** Before a run starts or resumes, its importer compares the free disk under its
  directory (`catalogues.dir/<name>`) with what the run still needs. While it is short, the run
  waits, and `pinakesd catalogue status` and the log say why. Only that file system is checked;
  size PostgreSQL's disk from the [storage model](#storage-model).
- **One large import at a time.** Full imports of Wikidata, MusicBrainz, OpenStreetMap and
  OpenAlex run one at a time, so their temporary files don't pile up: one cut off by a failure or
  a restart keeps the turn until it has finished. Updates and the other catalogues' runs take no
  turn and run beside them. Give `catalogues.dir` room for the largest large import and the runs
  beside it. A large catalogue switched off in the middle of its full import keeps its files there
  until it is on again and finishes, or until `pinakesd catalogue drop <name>` deletes its
  directory with its cards.
- **A contact.** Every importer needs `http.contact`; without it, it doesn't start and
  `catalogue status` says it waits for one.

### Sizes

Each catalogue at full size. The measured figures come from samples of the real files (each
catalogue's page, and the [small regional profile](#small-regional-profile)); the full-size
figures are estimates from them.

| Catalogue | Cards | A card in PostgreSQL, with its indexes | Database | First import | Downloads |
| --- | --- | --- | --- | --- | --- |
| `wikidata` | 21.4 million (estimate) | 1.6-2.1 KB on average (estimate: an average item has 4-5 keys); the first 100,000-150,000 items of the dump, older and better known than most, measured 3.3-3.9 KB with 11-13 keys | 35-45 GB (estimate) | 4-5 hours (estimate): 3 hours to download on two connections at Wikimedia's ~5 MB/s each, the read on half the cores, and about an hour to write again the ~60% of cards whose labels come later in the dump | The 104 GB dump once; then API requests |
| `musicbrainz` | 48.8 million (estimate) | 1.4-1.8 KB (measured: 1.43 KB on a 177,190-card sample of the whole dump, 1.77 KB on the 84,621 cards of the dump's first releases) | 70-90 GB (estimate) | About an hour (estimate): 15-20 minutes to read and sort, bound by the download (about 35 MB/s), about 40 minutes to write | 26 GB a dump, streamed; two dumps a week |
| `osm` | About 35 million for the planet (estimate); Switzerland 400,838 (measured) | 1.4 KB (1,391 B measured on Switzerland) | About 49 GB for the planet (estimate), and a few million rows of map-cell totals (Switzerland: 48,914 rows, 7.5 MB); Switzerland 0.56 GB | Up to 15 hours plus the download for the planet (estimate from a debug build's 673 cards a second; a release build wrote 5,420 a second on Luxembourg); Switzerland 596 s after the download (measured, debug build) | The planet's 96 GB file every 90 days (a region's extract every 30), and one change file a day (about 130 MB for the planet) |
| `openalex` | About 15 million (estimate) | 1.9-2.1 KB (1,855 and 2,132 B measured on samples) | 28-32 GB (estimate) | 4-7 hours (estimate); 3 hours 25 minutes measured on a busy machine for the 3.0 million works cited more than 150 times | 675 GB from S3 for each full import (the first new snapshot 180 days after the last); a new snapshot's newer files after |
| `podcastindex` | About 4.8 million (estimate) | 1.7-2.2 KB (1,678 and 2,143 B measured on samples) | 8-10.5 GB (estimate) | 15-30 minutes (estimate): the 1.9 GB download, then 3,900-10,700 cards a second (measured) | 1.9 GB a week |
| `software` | About 400,000 (396,252 measured on the full files) | 1.2-1.5 KB (1,241 and 1,486 B measured) | About 0.5 GB (estimate) | About a minute (measured: 50.5 s on the full files) | About 0.6 GB a day (the part of the crates.io dump read, F-Droid's 75 MB index, Flathub's 11 MB) |
| `tranco` | About 650,000 (estimate) | 1.65 KB (measured) | About 1.1 GB (estimate), and 0.15 GB for the list's million sites (measured) | The list in seconds; the homepages in about 46 hours (estimate: about 6 a second, 16 at a time), after the large imports | The 22 MB list a day; each homepage and robots.txt once per 90 days (about 140 GB in all at first, estimate) |
| `gleif` | About 3.5 million (estimate) | 2.6 KB (measured on 1,070,043 cards) | About 9 GB (estimate) | About 21 minutes (measured: 2,800 records a second) | 0.6 GB a month, and a few MB three times a day |
| `openfoodfacts` | About 3.8 million (estimate) | 2.3 KB (measured on 382,699 cards) | About 8.5 GB (estimate) | About 30 minutes (measured: 2,100 records a second) | 1.6 GB a month, and about 40 MB a day |
| All | About 133 million (estimate) | | 210-245 GB (estimate) | 20-30 hours of large imports, one at a time (estimate) | |

Every card also keeps its item's identifiers in other databases (`ids`, [what a card holds](operations.md#what-a-card-holds)).
The figures above leave them out, except `gleif`'s and `openfoodfacts`', measured with them; they
add, measured on the same kind of samples (`scripts/catalogue-sample`, the column's stored size,
compressed where PostgreSQL compresses it; the column has no index):

| Catalogue | Cards with `ids` (sample) | Identifiers a card | `ids` a card | Full size |
| --- | --- | --- | --- | --- |
| `wikidata` | All | 11 on a random item, 74 on the best-known (72.8 schemes: its identifier properties and sitelinks) | About 0.7 KB on a random item (649-704 B on 1,120 items); 1.43 KB on the 4,856 best-known | About 15 GB (estimate), +35-40% |
| `musicbrainz` | 48% (83,845 of 174,955) | 1.3 (ISRCs, ISWCs, URL relations by type) | 62 B | About 3 GB (estimate) |
| `osm` | 34% (847 of 2,456) | 0.65 (`uic_ref`, `network:wikidata`, `website`, `wikidata`, …) | 32 B | About 1.1 GB for the planet (estimate) |
| `openalex` | All | 14 (`openalex`, `source`, `doi`, `mag`, `issn`, `ror`, `orcid`, `pmid`, …) | 391 B | About 6 GB (estimate) |
| `podcastindex` | All | 3.1 (`podcastGuid`, `itunesId`, `link`, `originalUrl`) | 187 B | About 0.9 GB (estimate) |
| `software` | 88% (crates.io), all (F-Droid, Flathub) | 1.5-4.7 (links and licence) | 102-303 B | About 0.05 GB (estimate) |
| `tranco` | None | 0 | 0 | 0 |
| `gleif` | All | About 7 (its registers' numbers, BIC, ISIN, MIC, OpenCorporates, QCC) | 122 B (measured on 1,070,043 cards) | About 0.4 GB for 3.5 million (estimate), in the 9 GB above |
| `openfoodfacts` | All | The barcode's forms, its brands', categories' and labels' Wikidata items and food codes | 189 B (measured on 382,699 cards) | About 0.7 GB for 3.8 million (estimate), in the 8.5 GB above |
| All | | | | About 26 GB beyond the figures above (estimate), so 235-270 GB with the cards |

The text index takes 360-380 B a catalogue card (measured on 1.3 million real cards): about 50 GB
for all of them (estimate).

### Disk and memory while importing

| Catalogue | Free disk it waits for under `catalogues.dir` | Disk while it runs | Memory |
| --- | --- | --- | --- |
| `wikidata` | 129 GB before it knows the dump's size, then the dump's size and 4 GB; a resumed download what is left of it and 4 GB; with a `limit`, 12 KiB a card of it and 1 GB; 1 GB for an update | The dump until the import ends, and the label files (kept); with a `limit` no dump (it is read as a stream), but the best known cards read so far, about 5 GB for a million | Up to about 1 GB for the read (bounded queues; decoded text waiting to be cut is held near 512 MB), plus the labels of classes and genres, kept between updates (estimate: a few hundred MB; at most 16 million labels), and during an update one API answer at a time (up to 64 MB of JSON, a few hundred MB once parsed) |
| `musicbrainz` | 40 GB (`DISK_NEED`), less what a cut-off run left; the same with a `limit` | Sorted runs: 18.4 GB measured for an import of the 25.9 GB dump; about 21 GB for an update of all cards (estimate: the stored cards' hashes too) | 878 MB measured for the whole dump with a `limit` of a million; about 1.5 GB for all cards (estimate) |
| `osm` | The planet 215 GB (120 GB to resume); a region 2 GB, then three times its file once it is downloaded; an update 1 GB | The file, the node index (the planet's about 115 GB, dense: the import stops with `disk` past about 172 GB; a region's about twice its file, 16 bytes a node) and the set-aside relations (a few GB); removed once the import has finished | The planet up to about 4 GB: 2.5 GB for the relations' member ways, plus decoded blocks waiting (at most 2 per decoding thread, at most 8 threads, each at most about 250 MB; real blocks are a few MB); a region hundreds of MB (131-225 MB measured); an update about 1 GB (estimate), and a change file that would hold more than 1 GiB is refused (`size`) |
| `openalex` | Nothing (nothing is downloaded to disk; the cards' database share is sized apart) | Nothing | Up to 16 files' kept cards (50,000 cards each at most, the IDs that don't qualify counted 32 to a card: 1-2 GB at worst, a few hundred MB as a rule) and the IDs with a card (64-bit numbers, about 250-500 MB at full size) |
| `podcastindex` | 12 GiB (the database's cap), less what a cut-off run's unpacked database holds | The unpacked database (5 GB today) while a run reads it | Under 1 GB (54-83 MB measured) |
| `software` | 512 MiB | F-Droid's index (at most 512 MiB) while it is hashed; the rest is streamed | The crates of the dump, without READMEs, and their downloads, categories and keywords: at most 1 GiB as counted (about 150 MB today) |
| `gleif` | Nothing (the files stream) | Nothing | About 0.5 GB (measured on 1.07 million records) |
| `openfoodfacts` | Nothing (the files stream) | Nothing | About 0.13 GB (measured on the first tenth of the export) |
| `tranco` | Nothing | Nothing | Up to about 250 MB while a list loads (195-219 MB measured); 16 reads after, and the robots.txt rules kept for deferred pages (about 33 MiB at most: 2,000 origins, 16 KiB each counted with every rule's own memory) |

### Notes per catalogue

- **Wikidata** ([catalogue page](sources/wikidata_catalogue.md)). Catalogues are on by default: a
  daemon whose configuration has no `[catalogues]` section and sets `http.contact` starts the
  Wikidata importer, which downloads the 104 GB dump once the disk is free. An instance that
  should import nothing sets `[catalogues] enabled = false`; one that should import other
  catalogues but not Wikidata sets `[catalogues.wikidata] enabled = false`, or `limit = N` for its
  N best known items (the whole dump is read all the same, as a stream). An update asks the changed items' sitelinks first and reads in full only those with
  a Wikipedia article or a label the catalogue keeps: 24 items a second measured on one window of
  real changes, so a median day of changes (about 240,000 items) in about 3 hours, and the 2-3 days
  a first import starts behind in 6-8 hours (estimates).
- **MusicBrainz** ([catalogue page](sources/musicbrainz_catalogue.md)). An update writes only the
  cards that changed (0.9% of a sample's cards from one dump to the next). With a `limit`, a run
  reads and sorts the whole dump too, then writes only the best known cards.
- **OpenStreetMap** ([catalogue page](sources/osm_catalogue.md)). With the default
  `catalogues.osm.region = "planet"`, a daemon with the catalogue on downloads the planet file as
  soon as `catalogues.dir` has the room: set a region (`europe/switzerland`) on a small or staging
  instance, or switch the catalogue off. The map cells' triggers take about 40% of a card write
  (Switzerland: 100,000 located cards in 7.7 s with them, 4.7 s without). Updates wait while a full
  import runs, so the lag can pass the 2-day alert when the planet's import (every 90 days) waits
  for the large-import turn or free disk. The ODbL dump adds one line per imported place, written
  from one repeatable-read snapshot: Switzerland's took 32 s and 21 MB compressed (measured; its
  400,839 lines are the 400,838 places and the one place the run's lookups had cached), so the
  planet's about 45 minutes and 2 GB (estimate). The dump directory holds two copies while one is
  written.
- **The text index** reads each import's new cards in the background
  ([text index](operations.md#text-index)): 6,400 cards a second measured.

### Update jobs

Each importer runs its updates in the daemon, on its own:

| Catalogue | Update | How often | `CatalogueUpdateLag` after |
| --- | --- | --- | --- |
| `osm` | The region's change files; a full import that reads a new file | Looked for hourly, a new file daily; the full import every 30 days (the planet: every 90) | 2 days |
| `wikidata` | The recent changes | Every 15 minutes, at once while more than an hour behind | 2 days |
| `musicbrainz` | The next dump | `LATEST` read hourly; two dumps a week | 5 days |
| `openalex` | A new snapshot's newer files; a full import of the first new snapshot 180 days after the last full import | Daily look at the manifest | 100 days |
| `podcastindex` | The weekly database, read whole | Daily look, a new file weekly | 9 days |
| `software` | Each registry's file, read whole | Daily | 2 days |
| `gleif` | The delta files of the newest copy; a full import | Every 8 hours; the full import every 30 days | 2 days |
| `openfoodfacts` | The daily delta files; a full import | Looked for every 12 hours, a new file daily; the full import every 30 days | 2 days |
| `tranco` | The day's list, then the homepages that are due | The list daily; homepages as they fall due (at once while some are due); a homepage again after 90 days | 2 days |

The alert fires once a catalogue's lag has been past its allowed lag for 15 minutes. While the
updates catch up after a full import (`pinakes_catalogue_catching_up` is 1), it waits up to 5
days longer ([allowed update lag](operations.md#allowed-update-lag)). `pinakesd catalogue status`
shows each catalogue's last import and update, how current it is and why it waits;
`pinakes_catalogue_update_lag_seconds` is the lag the alert reads.

### Memory

PostgreSQL and the text index read fastest from memory. Size RAM for the importers that can run
at once, the daemon, PostgreSQL's cache of the catalogue indexes (about half of `catalogue_card`'s
size) and the text index, which the daemon reads memory-mapped through the page cache. With less,
part of both is read from disk and lookups and text searches slow down by the disk's latency
(not measured).

## Small regional profile

A regional instance imports one region of OpenStreetMap, the best known part of Wikidata and
MusicBrainz, and the software and Tranco catalogues. Set these in the configuration and leave the
rest as in `pinakes.example.toml`:

```toml
[http]
# contact = "operator@example.org" # Set your own address: the importers start once it is set.

[catalogues.wikidata]
limit = 100000
[catalogues.musicbrainz]
limit = 100000
[catalogues.osm]
region = "europe/luxembourg"
[catalogues.openalex]
enabled = false
[catalogues.podcastindex]
enabled = false
[catalogues.gleif]
enabled = false
[catalogues.openfoodfacts]
enabled = false
```

OpenAlex has only `min_citations`; Podcast Index, GLEIF, Open Food Facts, software and Tranco have
no size setting: the daemon imports each of them whole ([sizes](#sizes)). This block switches
OpenAlex, Podcast Index, GLEIF and Open Food Facts off, because whole they need more than the rest
of the profile (below).

### Measured

Measured on 2026-11-27 with a release build and PostgreSQL 16, on a shared 20-core host while
other builds ran (load average 40-60): times are one run each. Wikidata's and MusicBrainz's cards
were then the first of their dumps; a `limit` reads the whole dump today (below). Each catalogue was imported with
`pinakesd catalogue import NAME` while the daemon served searches. OpenStreetMap read the
Luxembourg extract and Wikidata the start of its dump. MusicBrainz read the first 143 MB of one
dump's files, OpenAlex, Podcast Index and crates.io the first 252-315 MB of their real files (all
with `--from`), F-Droid and Flathub their whole files, and Tranco its list and 45 homepages. The
run imported samples of OpenAlex and Podcast Index too.

| Catalogue | Read | Cards | First import | Import's peak memory | Database growth | One update |
| --- | --- | --- | --- | --- | --- | --- |
| `osm` | Luxembourg, 48 MB | 31,435 | 5.8 s (37 s with the download) | 131 MB | 46 MB | 2 daily change files: 0.7 s |
| `wikidata` | 340 MB of the dump, streamed | 100,000 | 181 s | 200 MB | 395 MB | 30 minutes of changes: 12 s |
| `musicbrainz` | 143 MB of one dump's files | 84,621 | 18 s | 158 MB | 150 MB | The next dump: 25 s |
| `openalex` | 252 MB of three works files | 8,063 | 2.2 s | 61 MB | 17 MB | A 42 MB newer file: 1.7 s |
| `podcastindex` | 315 MB of the archive | 845,813 | 215 s | 58 MB | 1.84 GB | The database again: 312 s |
| `software` | 348 MB (262 MB of the crates.io dump) | 262,236 | 86 s | 150 MB | 386 MB | The files again: 86 s |
| `tranco` | The list (22 MB) and 45 homepages | 10 | 23 s | 133 MB | 154 MB (the list's million sites) | 5 homepages: 1.2 s |
| All | 1.47 GB | 1,332,178 | 530 s | | 2.93 GB (a 2.95 GB database after the imports) | |

| Measure | Value |
| --- | --- |
| Daemon memory (RSS) | 55 MB at start; up to 412 MB while the text index read the new cards; 344 MB idle after the imports; 623-657 MB under a search load (4 clients, 37 searches a second); 891 MB at most, while the text index took in the updates' changes |
| Database (`pg_database_size`) | 2.95 GB; `catalogue_card` 2.76 GB, half of it indexes |
| Text index | 509 MB (382 B a card); 479 MB after the updates |
| `catalogues.dir` | At most 117 MB (OpenStreetMap's file and node index while it imports); 0.4 MB kept after |
| Text index behind an import | 16 s after Wikidata's, 132 s after Podcast Index's 845,813 cards |
| Search, busy host | Median 98 ms, 95th percentile 227 ms under the load above; 84 ms and 173 ms for one client |

The block above, run as configured, holds other amounts than this run (estimate): a database of
about 2.6 GB (Wikidata 0.5 GB, MusicBrainz 0.2 GB, OpenStreetMap 0.05 GB, software 0.5 GB and
Tranco 1.25 GB once its homepages are read) and a text index of about 0.5 GB. It downloads the
Luxembourg extract (48 MB) every 30 days and a change file a day, the 104 GB Wikidata dump once
and MusicBrainz's 26 GB for each dump, twice a week, both as streams, about 0.6 GB of software
files a day, and Tranco's 22 MB list a day and its homepages (about 140 GB in its first pass of
about two days).

For the block above, plan on 2 vCPU, 4 GB of RAM and 60 GB of disk, most of it the 40 GB a
MusicBrainz run waits for (its sorted runs take about 18 GB); without MusicBrainz 20 GB
(estimates). Reading Wikidata's dump takes 0.6-0.75 seconds of one core for each megabyte
(measured), so on 2 vCPU the first import takes most of a day (estimate). The daemon peaked at
891 MB with the importers in their own processes; with MusicBrainz's or Wikidata's running in it,
plan about 2 GB (estimate). The rest of the RAM holds the catalogue indexes and the text index. The disk holds the
database with room for updates, the text index twice during `reindex`, and the importers'
free-disk checks (1-3 GB each but for MusicBrainz's). OpenAlex and Podcast Index switched on and
imported whole add 43-50 GB of database with their identifiers, 7.5 GB of text index and Podcast
Index's disk check (12 GiB under `catalogues.dir`): about 4 vCPU, 32 GB of RAM (about 20 GB of catalogue indexes and
8 GB of text index) and 180 GB of disk (estimate). GLEIF and Open Food Facts add 17.5 GB of
database, about 3 GB of text index and nothing under `catalogues.dir`: about 16 GB of RAM and 95
GB of disk (estimate).

A bigger region grows only OpenStreetMap: its download, the node index (about twice the file) and
about 1.4 KB a card in PostgreSQL. Switzerland's 552 MB extract gives 400,838 cards and 0.56 GB.

## Staging and production

Two configuration files hold the whole configuration of each environment:

- [`deploy/staging.toml`](../deploy/staging.toml): the staging Nexus, one region of OpenStreetMap
  (`europe/switzerland`), the million best known items of Wikidata and of MusicBrainz, and the
  other catalogues whole.
- [`deploy/production.toml`](../deploy/production.toml): the production Nexus and every catalogue
  whole, the OpenStreetMap planet included.

Both use the public Nominatim ([Nominatim](#nominatim)), switch on the reach set
(`nexus_reach_set`, for a Nexus that serves `/v1/user/{id}/reach-set`) and leave every other key at
its default, except that staging gives searches more turns and each client a larger budget, as measured
with 30 users at once; a comment names each value that matters and its size. Neither holds a secret: the
database URL, the admin token, the contact and the provider keys come from the environment file,
[`.env.example`](../.env.example), which says for each provider key what it turns on and where to
get it. A test loads both files and `pinakes.example.toml` with the daemon's own loader, so a
renamed or unknown key fails it.

### Set up an instance

Follow these steps in order:

1. **PostgreSQL.** Run PostgreSQL 16, 17 or 18 (all tested in CI) with PostGIS 3.4 or newer and
   `pg_trgm` installed. Size its data disk from [what each instance needs](#what-each-instance-needs).
2. **An empty database.** As a superuser, create the role, the database it owns, and the two
   extensions in that database ([roles and extensions](operations.md#roles-and-extensions)). The
   role is no superuser:

   ```sh
   createuser --pwprompt pinakes
   createdb --owner pinakes pinakes
   psql --dbname pinakes --command 'CREATE EXTENSION postgis' --command 'CREATE EXTENSION pg_trgm'
   ```

3. **Volumes.** Create three, writable by UID/GID `10001:10001`, for the paths the image sets
   (estimates):

   | Volume | Mounted at | Staging | Production | Backup |
   | --- | --- | --- | --- | --- |
   | `pinakes-dumps` | `/var/lib/pinakes/dumps` (`osm.dump_dir`) | About 50 MB | About 4 GB | Yes ([ODbL dump](operations.md#odbl-dump)) |
   | `pinakes-catalogues` | `/var/lib/pinakes/catalogues` (`catalogues.dir`) | About 70 GB | About 270 GB | No |
   | `pinakes-search-index` | `/var/lib/pinakes/search-index` (`search.index_dir`) | About 24 GB (12 GB, twice during `reindex`) | About 100 GB (50 GB, twice during `reindex`) | No: rebuilt from the database when missing. Use local disk. |

4. **Environment file.** Copy `.env.example` to a file only its owner can read (`chmod 600`), and set
   `PINAKES__DATABASE_URL`, `PINAKES__ADMIN_TOKEN` (make one with `openssl rand -hex 32`),
   `PINAKES__HTTP__CONTACT` and the provider keys you have. The catalogue importers start once the
   contact is set.
5. **Configuration.** Copy `deploy/staging.toml` or `deploy/production.toml` and set
   `api.trusted_proxies` to the TLS proxy's address as the daemon sees it
   ([client addresses](#network-and-secrets)). UID 10001 must be able to read the file.
6. **Start.** The first start creates the schema on the empty database (a later version's upgrades
   it), then follows the Nexus feed
   and starts the catalogue imports (`--migrate` instead creates the schema and exits):

   ```sh
   PINAKES_IMAGE=ghcr.io/pubky/pinakes:v0.3.1
   for v in pinakes-dumps pinakes-catalogues pinakes-search-index; do docker volume create "$v"; done
   docker run --detach --name pinakes --restart unless-stopped \
     --read-only --cap-drop ALL --security-opt no-new-privileges \
     --tmpfs /tmp:rw,noexec,nosuid,size=64m \
     --publish 127.0.0.1:8090:8090 \
     --env-file /absolute/path/pinakes.env \
     --mount type=bind,source=/absolute/path/pinakes.toml,target=/etc/pinakes/pinakes.toml,readonly \
     --mount type=volume,source=pinakes-dumps,target=/var/lib/pinakes/dumps \
     --mount type=volume,source=pinakes-catalogues,target=/var/lib/pinakes/catalogues \
     --mount type=volume,source=pinakes-search-index,target=/var/lib/pinakes/search-index \
     "$PINAKES_IMAGE" --config /etc/pinakes/pinakes.toml
   ```

7. **TLS proxy.** Put it in front of the published port, and have it append the client's address
   to `X-Forwarded-For` ([network and secrets](#network-and-secrets)).
8. **Monitoring.** Scrape the private `/metrics` with the admin token and load the
   [supplied rules](../ops/README.md). The admin listener is on loopback inside the container, so
   either run the scraper in the container's network namespace (`--network container:pinakes`,
   target `127.0.0.1:9090`), or put both containers on a private network: add `--network <name>`
   and `--env PINAKES__ADMIN_LISTEN=0.0.0.0:9090` (the image's variable wins over the file) to
   step 6's `docker run`, set `admin_hosts` to the name the scraper uses, and don't publish port
   9090 ([network and secrets](#network-and-secrets)).
9. **Check the deployment.** After the first start and after each deploy:
   - `docker inspect --format '{{.State.Health.Status}}' pinakes` says `healthy`.
   - `curl --fail https://<public host>/v1/info` and `curl --fail 'https://<public host>/v1/search?limit=1'` answer.
   - `docker exec pinakes pinakesd --config /etc/pinakes/pinakes.toml catalogue status` shows each
     catalogue importing, or why it waits (`CatalogueNeedsContact` fires while no contact is set).
   - A few known links get full cards (`GET /v1/resources/by-uri?uri=…`).
   - `ProviderKeyRefused` stays quiet. It fires when a provider refuses a key (wrong, expired or
     revoked): replace the key and restart the container.

### What each instance needs

Estimates from the catalogues' [sizes](#sizes), the [small regional profile](#small-regional-profile)
and an OpenStreetMap import of Switzerland. Size PostgreSQL's data disk at 1.5 times the database,
for updates, a full import's rewrites and WAL; shared links add to it
([storage model](#storage-model)). RAM follows the [memory](#memory) rule.

| Need | Staging (estimate) | Production (estimate) |
| --- | --- | --- |
| PostgreSQL | About 70-80 GB: OpenAlex 28-32 GB, GLEIF 9 GB, Open Food Facts 8.5 GB, Podcast Index 8-10.5 GB, Wikidata 4.8 GB (measured; its million best known items are larger than the 1.6-2.1 KB average), MusicBrainz 2.1 GB (measured), Tranco 1.25 GB, OpenStreetMap 0.6 GB, software 0.5 GB, and about 8 GB for the [identifiers](#sizes) the cards keep (OpenAlex 6 GB) | About 235-270 GB: MusicBrainz 70-90 GB, OpenStreetMap 49 GB, Wikidata 35-45 GB, OpenAlex 28-32 GB, GLEIF 9 GB, Open Food Facts 8.5 GB, Podcast Index 8-10.5 GB, Tranco 1.25 GB, software 0.5 GB, and 26 GB for the identifiers |
| Text index (`search.index_dir`) | About 12 GB; 24 GB during `reindex` | About 50 GB; 100 GB during `reindex` |
| `catalogues.dir` | About 70 GB: a MusicBrainz update waits for 40 GB (its sorted runs take about 18 GB); beside it Podcast Index's run waits for 12 GiB, the first Wikidata import for 13 GB (it takes about 5 GB; an update waits for 1 GB), an OpenStreetMap update for 1 GB, and software for 512 MiB (OpenAlex, GLEIF, Open Food Facts and Tranco need none) | About 270 GB: the planet's import waits for 215 GB (the 96 GB file and the 115 GB node index), Wikidata's for 129 GB (its 104 GB dump), one at a time; beside it a MusicBrainz update waits for 40 GB, Podcast Index's run for 12 GiB, a Wikidata update for 1 GB, and software for 512 MiB (OpenAlex, GLEIF, Open Food Facts and Tranco need none) |
| Dump directory (`osm.dump_dir`) | About 50 MB (two copies) | About 4 GB (two copies) |
| Downloads | OpenAlex 675 GB from S3 for each full import; Switzerland's 552 MB extract every 30 days and a change file a day (kilobytes to a few MB); Wikidata 104 GB streamed once; MusicBrainz 26 GB streamed for each dump, twice a week (a limit reads the whole dump to find the best known); Podcast Index 1.9 GB a week; software 0.6 GB a day; GLEIF 0.6 GB and Open Food Facts 1.6 GB a month, and about 50 MB a day of their changes; Tranco's 22 MB list a day and its homepages (about 140 GB in the first pass) | OpenStreetMap 96 GB every 90 days and a change file a day (about 130 MB); Wikidata 104 GB once; MusicBrainz 26 GB for each dump; OpenAlex 675 GB for each full import; Podcast Index 1.9 GB a week; software 0.6 GB a day; GLEIF 0.6 GB and Open Food Facts 1.6 GB a month, and about 50 MB a day of their changes; Tranco 22 MB a day and its homepages (about 140 GB in the first pass) |
| RAM | 64 GB: about 30-34 GB of catalogue indexes, 12 GB of text index, up to 8 GB for the importers that run at once, 1-2 GB for the daemon | 256 GB: about 105-125 GB of catalogue indexes, 50 GB of text index, up to 10 GB for the importers that run at once (the planet's import up to 4 GB), the daemon; the rest caches card data. 192 GB holds the indexes alone |
| vCPU | 8 | 16 |
| First import | About 12-20 hours: Wikidata up to 11.5 hours (11 hours 24 minutes measured on a busy machine for its dump on one connection; a quiet server should be faster, not measured), OpenAlex 4-7 hours (every file is read from S3), MusicBrainz 1-1.5 hours (81 minutes measured on a busy machine), OpenStreetMap a few minutes, one at a time; Podcast Index, GLEIF, Open Food Facts and software beside them | 20-30 hours: OpenStreetMap up to 15 hours plus the download, Wikidata 4-5 hours, OpenAlex 4-7 hours, MusicBrainz about an hour, one at a time |

Tranco's first pass of homepage reads takes about two days after the large imports (estimate).
Each catalogue's update jobs and their cadence are in [update jobs](#update-jobs).

## Network and secrets

**Listeners.** Terminate TLS at a reverse proxy in front of the public listener (`listen`, port
8090). Keep the admin listener (`admin_listen`, `127.0.0.1:9090` by default) private:

- A non-loopback `admin_listen` requires `admin_token`; on loopback the daemon starts without one
  and logs a warning.
- The admin listener answers only a request whose `Host` is `localhost`, an IP address or a name
  in `admin_hosts`, and answers 421 to any other. A scraper that reaches it by name (another
  container's `pinakes:9090`) needs that name, as in `admin_hosts = ["pinakes"]`.
- Don't forward the public listener to the admin listener.

**Timeouts.** A request that takes longer than `limits.request_timeout_secs` (30 by default) is
answered 504. The listeners set no limit on connections, idle time or how slowly a request's
headers arrive: set those at the proxy.

**Client addresses.** Behind the proxy, list its address as the daemon sees it in
`api.trusted_proxies` (for the container above, the Docker bridge gateway, such as
`["172.17.0.1"]`). Have the proxy append the client's address to `X-Forwarded-For` (in nginx:
`proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;`). Then the per-address budgets,
dump downloads and each client's share of new previews (`limits.preview_new_per_client_per_hour`,
100 by default) are each client's own. With the list empty (the default), the header is never
read and every client behind the proxy shares the proxy's budget
([clients and budgets](operations.md#clients-and-budgets)).

**CORS.** Public routes allow every origin by default (`api.cors_allow_origins = ["*"]`), without
cookies or bearer credentials. Set exact origins, or `[]`, where that fits. Admin routes send no
CORS headers.

**Egress.** Allow outbound public HTTP(S) and the PKARR relays in `pubky.pkarr_relays`. Also deny
private, loopback, link-local and metadata addresses at the network layer. Pinakes checks and
pins DNS answers and checks redirects itself for every request a link can steer
([egress policy](operations.md#egress-policy)).

**Bulk files.** The OpenStreetMap catalogue reads its files and change files only from
`download.geofabrik.de`, `planet.openstreetmap.org` and the two buckets the planet's site redirects
them to (`osm-planet-eu-central-1.s3.dualstack.eu-central-1.amazonaws.com`,
`osm-planet-us-west-2.s3.dualstack.us-west-2.amazonaws.com`), over https, following redirects only
to those names. The other catalogues read theirs from `dumps.wikimedia.org` and
`www.wikidata.org` (Wikidata), `data.metabrainz.org` (MusicBrainz), `openalex.s3.amazonaws.com`,
`public.podcastindex.org`, `tranco-list.eu`, `static.crates.io` (and `cloudfront-static.crates.io`,
which it redirects to), `f-droid.org` and `dl.flathub.org`; Tranco's homepage reads go to the listed
sites through the egress policy. Allow them where outbound traffic is filtered by host.

**Nexus and Nominatim.** These are trusted upstreams the operator configures, outside that
policy: their clients follow no redirect and don't apply the DNS pinning or the private-address
refusal. Protect their configuration and DNS. Their URLs cannot hold user info, a query or a
fragment. A protected Nexus gets `PINAKES_NEXUS_AUTHORIZATION`, never a URL with credentials.

**Secrets.** Set an operator contact (`[http] contact`), inject secrets through a protected
environment file, and keep tokens out of logs. Set up only the providers you use
([API keys](api-keys.md)).

## Day-two checklist

1. **Before an upgrade,** take a backup and test a restore. The daemon refuses a database built
   from another version of the schema file. Follow the upgrade procedure in
   [schema](operations.md#schema), and never recreate a production database as a shortcut.
2. **Before re-extraction,** stop the daemon, run `pinakesd --config <path> reextract <route…|all|also-on>`,
   then start it again. [Re-extraction](operations.md#re-extraction) lists the routes and queues
   each one affects.
3. **After a change,** check public `/v1/info`, a few representative cards and searches, the
   private admin info and queue progress. Process health alone doesn't show that ingestion or
   credentialed enrichment works.
4. **Monitoring:** scrape the private `/metrics` and load the [supplied rules](../ops/README.md).
   Alert on stalled ingestion, dead letters, queue backlog and canary failures. Canaries are on by
   default. Every `limits.canary_interval_secs` (6 hours) they send real requests to event platforms
   and read the web, OSM (Nominatim), media, ISBN and DOI samples. `[canary] enabled = false` stops
   them ([canaries](operations.md#canaries)).
5. **Attribution and caches:** keep OpenStreetMap attribution and the dump available. Don't put a
   cache in front of social excerpts that would keep them after Pinakes refreshes or purges them.
   Each source's credit and limits are on its page in the [source catalogue](sources/README.md).
