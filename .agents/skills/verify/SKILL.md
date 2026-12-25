---
name: verify
description: "Use before calling a change done. How to prove a change to Pinakes works: the checks per kind of change, cheapest first, what a pass looks like and what it does not prove."
---

# Verify a change

Run the checks for what you changed, cheapest first, and stop at the first failure. Then look at the
real answer once: a green test says the code does what the test expects, not that the card is right.

[AGENTS.md](../../../AGENTS.md#build-and-test) lists every command. This page says which ones to run
when.

## Before you start

- Work from the repository root.
- Most tests need PostgreSQL ([setup](../../../README.md#run-locally)). Point `DATABASE_URL` at a server
  you may create databases on, never at one that holds data you need:

  ```sh
  export DATABASE_URL='postgresql:///postgres?host=/var/run/postgresql'
  ```

- A first build takes several minutes. After that one test file runs in seconds (`api` in two minutes),
  and all unit tests (`cargo test -p pinakes-core --lib`) in about two minutes.
- `cargo test` with a name that matches nothing also passes. Read the count in `test result`: `0 passed`
  checked nothing.

## Always

| Check | Time | A pass | Does not prove |
| --- | --- | --- | --- |
| `cargo fmt --all -- --check` | seconds | No output | Anything about behaviour |
| `scripts/ci/diff-check` | seconds | Exit 0: no whitespace errors against `origin/main` | |
| `cargo clippy -p pinakes-core --lib --bins -p pinakesd -- -D warnings` | about a minute | Exit 0 | That the tests are clean: the full gate checks them too |
| `scripts/verify-no-capability-urls` | half a minute | No output, exit 0 | That no other secret is in the change: read your diff |

**A new test must be seen failing without the fix.** Take the fix out and keep the test, run the test,
read that it fails for the reason you fixed, then put the fix back and run it again. A test that
passes both times checks nothing.

## By what you changed

Run the narrow test while you work, then [the full gate](#the-full-gate) once before you hand over.

### Docs, comments or agent guides

1. Check that each relative link and `#anchor` you wrote exists. No test does this.
2. Some tests read the docs. Run the ones for the file you changed:

   | File | Test |
   | --- | --- |
   | `docs/operations.md` | `cargo test -p pinakes-core --lib operations_md_documents_every_limit` and `scripts/check-ops` |
   | `docs/deployment.md` | `cargo test -p pinakes-core --lib the_deployment_guide_s_configurations_load` and the workflow contracts (below) |
   | `docs/api.md` | `cargo test -p pinakes-core --test recipes the_api_docs_list_every_recipe` and `cargo test -p pinakes-core --lib the_search_rows_name_every_argument` |
   | `docs/sources/` | `cargo test -p pinakes-core --lib each_source_and_family_has_its_page` and `cargo test -p pinakes-core --lib the_registry_is_alphabetical_and_each_source_is_complete` |

These tests find a missing row or name. They don't check that a sentence is true: compare it with the
code.

### A resolver, a source or a parser

1. `cargo test -p pinakes-core --lib <module>` runs the module's unit tests against recorded answers.
2. `cargo test -p pinakes-core --test <name>` runs an integration test. The file names are in
   `crates/pinakes-core/tests/`.
3. `scripts/scrub-publisher-keys --check` when you recorded a page.
4. `scripts/check-removals <source>` when you touched a source: it can still be removed cleanly. It
   checks the last commit, so commit first.
5. [Look at the card](#see-it-running) of a real link. Fixtures are what the service answered on the
   day they were recorded, and don't show that it still answers so.

Stored cards keep what the old code read. Say in the pull request which `pinakesd reextract` an
operator runs.

### A catalogue importer

1. `cargo test -p pinakes-core --test catalogue_importers`, the importer's own file (`catalogue_osm`,
   `catalogue_wikidata`, …), and `search_catalogue`.
2. A small real import into a database of its own, dropped at the end. It downloads from the publisher:

   ```sh
   cargo build -p pinakesd
   PINAKESD=target/debug/pinakesd PINAKES__HTTP__CONTACT=<your address> scripts/catalogue-sample osm
   ```

   When only `update changed cards` fails, nobody edited the region in the last three days: add
   `--days 6`. A sample shows that today's files are read correctly, not that the whole catalogue fits its time,
   memory and disk.

### An alias rule

`cargo test -p pinakes-core --test spellings`. When it fails because answers moved, read each changed
line before you copy the new file: a root that disappears breaks tags people have already written
([spelling vectors](../../../docs/api.md#spelling-vectors)).

### Keys, groups or matching

`cargo test -p pinakes-core --test groups`, then `also_on`, `same_event` or `same_recording`. Add a
case for two things that must stay apart, not only for the two that must join.

### The API or search

1. `scripts/openapi`, then `git diff docs/openapi.json`: the difference is what clients will see.
2. `cargo test -p pinakes-core --test api`, and `agents` for the guide and MCP.
3. For a new query, read its `EXPLAIN (ANALYZE, BUFFERS)` on a table of realistic size. Tests hold a
   few rows, where every plan is fast.

### The schema

1. `cargo test -p pinakes-core --test schema`: a new database and one upgraded in place.
2. The workflow contracts (below): released migrations are unchanged.
3. `cargo test -p pinakes-core --test geo_osm`: OpenStreetMap values stay in their tables. Without
   `psql`, `pg_dump`, `rg` and `python3` this part is skipped; `PINAKES_REQUIRE_BOUNDARY_TOOLS=1` makes
   it fail instead.

None shows how long the migration takes on a large database. The workflow `PostgreSQL versions` runs the
gate on 17 and 18 for a schema change; it is not a required check, so read its result.

### Dependencies

`PINAKES_CI_TOOLS="$(mktemp -d)" scripts/ci/deny`: advisories, licences and sources of the locked crates.
It takes seconds and reads the live advisory list, so it can fail without a change here.

### Configuration, metrics and alerts

- `cargo test -p pinakes-core --lib config` checks the example files and the documented limits.
- `scripts/check-ops` checks that every alert and dashboard names a metric that exists. The alert
  rules' own tests run only where `promtool` is installed; read the output to see whether they did.

### Workflows, scripts or the Dockerfile

```sh
python3 -m venv /tmp/pinakes-ci && /tmp/pinakes-ci/bin/pip install -r scripts/ci/requirements.txt
/tmp/pinakes-ci/bin/python scripts/ci/test_contracts.py
PINAKES_CI_TOOLS="$(mktemp -d)" scripts/ci/check
```

Under a minute together. A pass is `OK` from the first and exit 0 from the second, which downloads
its linters (x86-64 Linux). The image itself is built and started only by the CI jobs
`Build and smoke image (amd64)` and `(arm64)`.

## See it running

Two ways to look at the real API. Swagger UI is at `/swagger-ui` in both.

**On fixtures, offline.** Everything is real except the network: ingestion, queue, resolvers, groups
and API.

```sh
cargo run -p pinakes-core --example e2e_stack
```

It prints one line of JSON with its address (`pinakes`) and serves until you press Ctrl-C. It then
drops its database and exits with `Error: interrupted`, which is normal. It starts with no cards.
Preview a link it has a fixture for; `/mock/config` lists them under `samples`:

```sh
PINAKES=http://127.0.0.1:<port>   # the address it printed
curl -s "$PINAKES/mock/config" | python3 -m json.tool | grep '"uri"'
curl -s -H 'Content-Type: application/json' -d '{"uri":"<one of them>"}' "$PINAKES/v1/resolve"
```

**On the real web.** Run the daemon on a database of its own:

```sh
createdb pinakes_verify
cp pinakes.example.toml pinakes-dev.toml
PINAKES__DATABASE_URL='postgresql:///pinakes_verify?host=/var/run/postgresql' \
PINAKES__CATALOGUES__ENABLED=false PINAKES__CANARY__ENABLED=false scripts/dev
curl -s -H 'Content-Type: application/json' -d '{"uri":"https://example.org/"}' \
  http://127.0.0.1:8090/v1/resolve
```

Leave the catalogues off: once `[http] contact` is set, the example configuration imports all of them,
which is hundreds of gigabytes of downloads. Without a Nexus the log says that ingestion will retry;
previews work all the same. Afterwards, stop it with Ctrl-C and run `dropdb pinakes_verify`.

Read the card as a client would: right type and name, a description that is not boilerplate, an image
that loads, sensible `also_on` and `open_in`. Compare it with the page itself. When you changed
something a person sees (Swagger UI, the page at `/mcp`), open it in a browser, take a screenshot and
look at it.

## The full gate

| Check | Time in CI | A pass | Does not prove |
| --- | --- | --- | --- |
| `scripts/test` | about 30 minutes | Every test result `ok`, exit 0 | That live services still answer as recorded, or that a query is fast on a full database |
| `scripts/e2e --mock` | about 2 minutes | A JSON report with `"ok": true` | Anything about a real Nexus or homeserver |

`scripts/test` stops at the first test file that fails. To see every failure at once:
`cargo test --workspace --no-fail-fast`.

The pull request must be green on `Full test gate and mock e2e` and on both `Build and smoke image`
jobs, for its last commit. When a change depends on a live service, `scripts/e2e --live-recipes` asks
each public example once ([what it needs](../../../e2e/README.md#the-public-recipes-live)).

## Say what you checked

In the pull request, name the commands you ran and their results, what you looked at, and what you did
not check.
