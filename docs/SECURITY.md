# Security

What Pinakes protects, from whom, and which code does it. Read it before you change how Pinakes
fetches, stores or answers, and before you review such a change. To report a problem, see
[Report a vulnerability](#report-a-vulnerability).

Paths are under `crates/pinakes-core/src/` unless they start with `crates/`.

## What we protect

- **The operator's network.** Pinakes fetches links that strangers choose, from inside that network.
- **The operator's secrets**: provider keys, the admin token, the database and Nexus credentials.
- **Credentials in links people post**, such as a private calendar's share address.
- **People's words**: a deleted post must not live on in a card.
- **The truth of the index**: one page must not take over another thing's card or group.
- **The service itself**: one client, link or upstream must not stop it for the others.

## Who we don't trust

| Who | What they control |
| --- | --- |
| Anyone who posts on Pubky | Which links are fetched |
| Any web page, feed or API answer | Every byte it sends, its redirects and its DNS |
| Any caller of the public listener | The request, its size and its rate |
| A PKARR relay | Whether it answers; not what a signed record says |

Trusted: the operator, the configuration file and environment, the database, and the Nexus and
Nominatim the operator names. Catalogue files come from publishers fixed in the code, or from
a file or address the operator names; their content is still checked, within caps.

## What enforces it

| Rule | Where |
| --- | --- |
| Every request a link can steer goes through one client. It refuses non-public addresses and the ports of other known services (mail, SSH, …), connects only to the address it checked, and checks each redirect again (at most three). | `resolver/egress.rs` ([egress policy](operations.md#egress-policy)) |
| Every body has a size cap and every fetch a deadline. | `resolver/egress.rs` ([body caps](operations.md#body-caps)) |
| HTML is parsed in a child process with limits on CPU time and memory. | `resolver/html.rs` ([HTML parsing](operations.md#html-parsing)) |
| A Pubky object's homeserver comes from a record signed by the owner's key. | `resolver/pubky.rs` ([Pubky](operations.md#pubky)) |
| A link that carries a credential is not previewed, not sent to another service, and named nowhere in what is stored except as the link itself. The addresses it holds are not geocoded. | `capability.rs` ([the rules](api.md#links-that-carry-a-credential)) |
| Secrets come from the configuration or the environment and print as redacted. Log lines name a link by its host only. | `SecretKey` in `event/adapters/mod.rs`; `log_host` and `redact` in `resolver/mod.rs` ([logs](operations.md#logs)) |
| A provider's key goes only to that provider and never through a redirect. | `sensitive` requests in `resolver/egress.rs` |
| A key that joins two links comes from a hub, a service's own record, a registry whose landing page confirms it, or an organiser's own calendar; never from a page's claim alone. | `group_keys.rs`, `groups.rs` ([keys and groups](design.md#keys-and-groups)) |
| A link somebody only previewed is shown by its own card alone. | `only_previewed` in `migrations/` ([previews](api.md#resolution-and-status)) |
| An item the operator took down is in no public answer, stays down through imports and refreshes, and its link is not fetched. The public log names no link, ID or title. | `suppression.rs`, `migrations/0004_suppression.sql` ([suppressed items](api.md#suppressed-items)) |
| A post confirmed gone loses its text, image, facts and change history. | `changes.rs` ([social content](design.md#social-content)) |
| Card text is plain text, and an embed address is `https` on a public name without a credential. | `resolver/html.rs`, `embed.rs` (`safe_src`) |
| Requests are budgeted per client address, new previews per client and per instance; heavy searches wait for a turn. | `api/mod.rs`, `api/state.rs` ([budgets](operations.md#clients-and-budgets)) |
| The admin listener is on loopback by default, needs a token anywhere else, and refuses a foreign `Host`. | `config.rs`, `admin_host` and `admin_auth` in `api/mod.rs` ([network](deployment.md#network-and-secrets)) |
| A catalogue import that would remove far too much is refused. | `catalogue/run.rs` ([importer rules](operations.md#importer-rules)) |
| Dependencies are checked for advisories, licences and sources; CI actions and base images are pinned. | `deny.toml`, `scripts/ci/deny`, `scripts/ci/test_contracts.py` |
| The image runs as an unprivileged user and exposes only the public port. | `Dockerfile`, `scripts/ci/container-smoke` |

The repository itself holds no secrets: tests refuse private calendar links
(`scripts/verify-no-capability-urls`) and publishers' keys in recorded pages
(`scripts/scrub-publisher-keys --check`).

## Accepted on purpose

- **The public API has no login and allows every browser origin.** It serves public data, sends no
  cookies and takes no credentials. An operator can narrow `api.cors_allow_origins`.
- **On loopback the admin listener may run without a token.** Startup logs a warning. Set
  `admin_token` when other programs on the machine are not trusted.
- **Nexus and Nominatim are reached without the address checks**, because operators run them on
  private addresses. No link can change their URLs. Protect their configuration and DNS.
- **Connection counts and slow clients are left to the reverse proxy**, which has to be there for TLS
  anyway ([timeouts](deployment.md#network-and-secrets)).
- **A posted link that carries a credential is still read from its own site.** Its author made it
  public; Pinakes only keeps it from spreading further.
- **A relay can withhold a record.** The object then gets no new card; it cannot get a false one.
- **A 451 tells that an item was taken down.** Someone who already has its link or ID can learn that
  this instance took it down, not why or by whom. The lookups answer as for an unknown link.
- **An item that is down stays in the database**, so that it can be lifted. An operator who must delete
  the data does that in the database.
- **Advisories ignored in [`deny.toml`](../deny.toml)** each state their reason there.

## Not a problem here

Please don't report these again:

- `POST /v1/resolve` makes the server fetch a URL. That is its job; the egress rules are the
  protection. A way around those rules is a real finding.
- `viewer` in a search is not authenticated. It selects whose public follow list is used, and nothing
  per viewer is stored.
- `GET /healthz` answers without a token. It says only whether the daemon is healthy.
- Card images and embeds point to other sites. Pinakes never loads them; the client decides when to
  ([embed](api.md#embed)).
- Keys, tokens and links in tests and fixtures are synthetic or replaced by placeholders.

## Report a vulnerability

Don't open a public issue. Write to [security@synonym.to](mailto:security@synonym.to), as the
[Pubky security policy](https://github.com/pubky/.github/blob/main/SECURITY.md) describes: name the
version or commit, what goes wrong and how to reproduce it.
