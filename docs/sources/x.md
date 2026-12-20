# X

Pinakes reads X (Twitter) posts from X's syndication endpoint (the one X's own embeds read), with
X's oEmbed endpoint when that gives no post, and profiles from their pages' Open Graph tags. No key or account is needed. Posts and profiles are social content.

| | |
| --- | --- |
| Source | `x`, official source |
| Links | `x.com/{handle}/status/{id}`, `x.com/{handle}`, `x.com/i/web/status/{id}`, `x.com/i/status/{id}`; the same on `twitter.com` |
| Fetches | `GET https://cdn.syndication.twimg.com/tweet-result?id={id}&lang=en&features=…&token={token}&…` (with `Origin` and `Referer` `https://platform.twitter.com`) for a post, then `GET https://publish.x.com/oembed?omit_script=true&dnt=true&url={post}` when that gives none; `GET https://x.com/{handle}` for a profile |
| Credentials | None |
| Rate | Shared per-host default (`limits.host_requests_per_second`) on `cdn.syndication.twimg.com`, `publish.x.com` and `x.com` |
| Refresh | Within the hour (social content). A link the site refuses: after 1 day, doubling to every 7 days ([refusals](../operations.md#failures-and-retries)) |
| Card types | `SocialMediaPosting` (post), `Person` (profile) |
| Keys | None (facts only) |
| Social content | Yes: 200-character excerpt of a post, purged when deleted ([social content](../design.md#social-content)) |
| Credit | None |
| Switch | `[sources.x] enabled`, on by default |

## Links

The roots are:

- a post: `https://x.com/{handle}/status/{id}`;
- a profile: `https://x.com/{handle}`.

These links are [aliases](../api.md#aliases) of the root:

- the same addresses on `www.x.com`, `mobile.x.com`, `twitter.com`, `www.twitter.com` and
  `mobile.twitter.com`, or with `http`;
- a handle with capitals (roots are lower case);
- a post's address with anything after the ID, such as `/photo/1`.

`https://x.com/i/web/status/{id}` and `https://x.com/i/status/{id}` name a post without its author.
They become aliases of the root after a read in which X names the author.

A handle is 1 to 15 letters, digits and underscores. A post ID is a number of at most 20 digits.

Not read here: X's own pages (such as `/home`, `/search`, `/explore` and `/i/lists/…`) and a
profile's sub-pages (such as `/{handle}/likes`).

## What it fetches

### Posts

First one request to X's syndication endpoint with `Origin: https://platform.twitter.com` and
`Referer: https://platform.twitter.com/`: the post's ID, `lang=en`, react-tweet's `features` list,
its `token` (`((id / 1e15) * π)` written in base 36, without its zeros and point), and the
deterministic extra query parameters X's embed widget computes from the post's ID. An answer
naming the post (`__typename` `Tweet`, the same ID) is the card.

Any other answer (a 404, an empty object, a `TweetTombstone`, a refusal, an access wall, an answer
that is not JSON, whose content type the fetch refuses or that names another post) sends the read to
X's oEmbed endpoint. `url` is the post's root, or `https://x.com/i/web/status/{id}` for a link
without an author. A 400 or 404 is `missing`. An answer for another post, an answer that is not a
JSON object and any other status are errors, and the read is retried. A 429 or a server error from
the syndication endpoint waits as below. A read of it that fails is never "no such post": oEmbed is
not asked, and a card read before stays ([failures](../operations.md#failures-and-retries)). A
failed connection is retried with backoff and never dead-letters. A failed name lookup waits as a
service outage does: the card stays `ok`, and the link dead-letters only after three days of them. A
timeout is charged once more than `limits.timeout_grace` come in a row, and the link dead-letters
after `limits.max_failures` charged ones. A TLS or protocol failure, a body cut short and an answer
over the size cap (which repeats on every read) are errors: the card stays stored, marked `error`,
and the link dead-letters after `limits.max_failures`.

### Profiles

One request for the profile's page, `https://x.com/{handle}`. A 404 or 410 is `missing`. Any status
that is neither listed here nor a refusal is an error, and the read is retried.

For either request, a 429 waits at least the time X names (up to an hour), or 5 minutes when it
names none. A 408 or a server error waits at least a minute.

### Refused requests

X refuses a request with a sign-in redirect, a challenge page, or a 401 or 403; for a profile's
page, a 451 counts too. A link never read before then gets the card of its shape alone, "Post on
x.com" or "Profile on x.com", with the description "Blocked by the site." and the `blocked` fact.
The link still resolves, groups and counts. A refusal on a refresh keeps the card read before. After
a refusal the link is asked again after a day, then after 2, 4 and 7 more days, and every 7 days
while one refusal follows another ([refusals](../operations.md#failures-and-retries)).

## Card

### Posts

A post is a `SocialMediaPosting`.

- `name` is the first 120 characters of the text on one line, or "Post by {author}" for a post
  without text.
- `description` is the first 200 characters of the text, with its line breaks and paragraphs.
- The `pic.twitter.com/…` and `pic.x.com/…` links that X appends at the end of the text for photos
  and videos are left out of both. Read from the syndication endpoint, links show as X shows them
  (`display_url`).
- `image` is the first photo (at X's `medium` size) or video still, none when X marks the media
  sensitive; empty when the oEmbed answer made the card.
- `post` is the post as X's embed shows it ([post](../api.md#post)): the author with their mark
  (`verified_type` `blue`, `business` or `government`) and avatar shape, the text with its links,
  mentions, hashtags and cashtags, up to 4 photos at X's `medium` size, a video's or GIF's still
  with its MP4 to play (the best one of at most 720p), the quoted post, likes, replies and
  reposts. From the oEmbed answer, `post` has the text, the author and the time the post's ID
  carries (none for an ID from before November 2010), without media or counts.
- `embed` is X's own frame for the post, from the link alone ([embed](../api.md#embed)).

### Profiles

A profile is a `Person` named by its display name, with its bio, without e-mail addresses, as
`description` and its avatar as `image`.

The card takes these only from the profile's own page, and only when the page's title names the
link's handle (`Name (@handle) on X`). Otherwise it is the plain card: "Profile on x.com" with the
`handle` fact.

- When the fetch ended at another address, a stored card that says more stays until a second read,
  an hour later by default (`limits.missing_ttl_secs`, at least an hour), answers the same.
- When the profile's own page does not name the handle, the plain card replaces the stored one at
  once.

### Facts

| Fact | Meaning |
| --- | --- |
| `author` | For a post: the author's handle |
| `author_name` | For a post: the author's display name |
| `published` | For a post: its date (`YYYY-MM-DD`) |
| `handle` | For a profile: its handle, in lower case |
| `blocked` | `true` when X refused the request |

## Keys and groups

X cards have no keys. Handles and post IDs join nothing.

## Credit

The card credits nothing. A post's author is in `author` and `author_name`.

## Turn it off

```toml
[sources.x]
enabled = false
```

X links then get ordinary web cards. A post's `embed` stays, because it comes from the link alone.

## Examples

- `https://x.com/jack/status/20`
- `https://x.com/X` (a profile)
