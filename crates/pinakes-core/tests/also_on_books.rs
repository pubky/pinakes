//! The `books` also-on source against its recorded answers (`common::media`).
mod common;

use common::media::*;
use pinakes_core::{
    also_on::{books::Books, Fact, Found, Source},
    config::Config,
};

#[tokio::test]
async fn a_printed_book_and_its_work() {
    let recorded = Recorded::new();
    let cx = cx(recorded.clone(), Config::default());
    let s = subject("isbn:0743273567", None, None);
    assert!(Books.applies(&s));
    let found = Books.lookup(&cx, &s).await.unwrap();
    assert_eq!(
        keys(&found),
        [
            "openlibrary:edition:OL23109860M",
            "openlibrary:work:OL468431W"
        ]
    );
    // The work's Q-id is a fact: an edition reaches the item one way only, and an edition is
    // not its work (editions of one work never join).
    assert!(found.facts.contains(&Fact::new("wikidata", "Q214371")));
    // The work's item gives its author, genres and first publication as facts.
    for fact in [
        Fact::new("author", "F. Scott Fitzgerald"),
        Fact::new("genre", "tragedy"),
        Fact::new("genre", "Great American Novel"),
    ] {
        assert!(found.facts.contains(&fact), "{fact:?} {:?}", found.facts);
    }
    assert!(found
        .facts
        .iter()
        .any(|f| f.name == "first_published" && f.value.starts_with("1925")));
    assert_eq!(
        links(&found),
        [
            (
                "Open Library",
                "https://openlibrary.org/books/OL23109860M",
                "openlibrary"
            ),
            (
                "Open Library",
                "https://openlibrary.org/works/OL468431W",
                "openlibrary"
            ),
            (
                "Internet Archive",
                "https://archive.org/details/greatgat00fitz",
                "openlibrary"
            ),
            (
                "Goodreads",
                "https://www.goodreads.com/book/show/4671",
                "openlibrary"
            ),
            (
                "LibraryThing",
                "https://www.librarything.com/work/2964",
                "openlibrary"
            ),
            (
                "Google Books",
                "https://books.google.com/books?id=iXn5U2IzVH0C",
                "openlibrary"
            ),
            ("Amazon", "https://www.amazon.com/dp/0743273567", "isbn"),
            (
                "Goodreads",
                "https://www.goodreads.com/work/editions/245494",
                "wikidata"
            ),
            (
                "Project Gutenberg",
                "https://www.gutenberg.org/ebooks/64317",
                "wikidata"
            ),
        ]
    );
    assert!(
        found
            .links
            .iter()
            .filter(|l| l.via == "wikidata")
            .all(|l| l.kind.as_deref() == Some("work")),
        "the item's pages are the work's"
    );
    // Each link is named by the edition or the work it is a page of, so a tagged one joins.
    let edition = Some("openlibrary:edition:OL23109860M");
    let work = Some("openlibrary:work:OL468431W");
    for (uri, key) in [
        ("https://openlibrary.org/books/OL23109860M", edition),
        ("https://openlibrary.org/works/OL468431W", work),
        ("https://www.goodreads.com/book/show/4671", edition),
        ("https://www.librarything.com/work/2964", work),
        ("https://www.amazon.com/dp/0743273567", edition),
        ("https://www.goodreads.com/work/editions/245494", work),
    ] {
        assert_eq!(key_of(&found, uri), key, "{uri}");
    }
    assert!(
        !recorded.seen().iter().any(|u| u.contains("itunes")),
        "a printed ISBN is never asked of iTunes"
    );
}

#[tokio::test]
async fn a_work_link() {
    let cx = cx(Recorded::new(), Config::default());
    let hobbit = Books
        .lookup(
            &cx,
            &subject(
                "https://openlibrary.org/works/OL27482W/The_Hobbit",
                None,
                None,
            ),
        )
        .await
        .unwrap();
    assert_eq!(keys(&hobbit), ["openlibrary:work:OL27482W"]);
    assert!(hobbit.facts.contains(&Fact::new("wikidata", "Q74287")));
    assert!(hobbit
        .facts
        .contains(&Fact::new("author", "J. R. R. Tolkien")));
    assert!(links(&hobbit).contains(&(
        "Goodreads",
        "https://www.goodreads.com/work/editions/1540236",
        "wikidata"
    )));
    assert_eq!(
        key_of(&hobbit, "https://www.goodreads.com/work/editions/1540236"),
        Some("openlibrary:work:OL27482W")
    );
    assert!(
        hobbit.links.iter().all(|l| l.kind.is_none()),
        "the work itself"
    );
    // Dune's work has no Wikidata item naming it (the item names merged and wrong IDs): the key
    // only. A merged ID is followed to the work it is now.
    let dune = Books
        .lookup(
            &cx,
            &subject("https://openlibrary.org/works/OL893414W", None, None),
        )
        .await
        .unwrap();
    assert_eq!(keys(&dune), ["openlibrary:work:OL893414W"]);
    assert!(dune.links.is_empty() && dune.facts.is_empty());
    let merged = Books
        .lookup(
            &cx,
            &subject("https://openlibrary.org/works/OL893415W", None, None),
        )
        .await
        .unwrap();
    assert_eq!(keys(&merged), ["openlibrary:work:OL893414W"]);
    assert_eq!(
        links(&merged),
        [(
            "Open Library",
            "https://openlibrary.org/works/OL893414W",
            "openlibrary"
        )]
    );
    assert_eq!(
        merged.links[0].key.as_deref(),
        Some("openlibrary:work:OL893414W")
    );
}

#[tokio::test]
async fn an_ebook_on_apple_books() {
    let recorded = Recorded::new();
    let cx = cx(recorded.clone(), Config::default());
    let found = Books
        .lookup(&cx, &subject("isbn:9780804139038", None, None))
        .await
        .unwrap();
    assert!(links(&found).contains(&(
        "Apple Books",
        "https://books.apple.com/us/book/id721429965",
        "itunes"
    )));
    assert!(
        key_of(&found, "https://books.apple.com/us/book/id721429965")
            .is_some_and(|k| k.starts_with("openlibrary:edition:")),
        "found by the edition's ISBN"
    );
    assert!(!found.links.iter().any(|l| l.site == "Amazon"));
}

#[tokio::test]
async fn an_unknown_isbn_finds_nothing() {
    let recorded = Recorded::new();
    let cx = cx(recorded.clone(), Config::default());
    let found = Books
        .lookup(&cx, &subject("isbn:9798999999993", None, None))
        .await
        .unwrap();
    assert_eq!(found, Found::default());
    assert_eq!(recorded.seen().len(), 1);
}

/// A Goodreads book page names an edition (P2969): its Wikidata item has no Open Library ID, so
/// the work it is an edition of (P629, The Hobbit) is read, and its Open Library work is looked
/// up as from an Open Library link. Goodreads' work page reaches the same work directly (P8383).
/// The Open Library work is a link, and no Goodreads page is (the card is Goodreads').
#[tokio::test]
async fn a_goodreads_book_reaches_its_work_through_wikidata() {
    let cx = cx(Recorded::new(), Config::default());
    for uri in [
        "https://www.goodreads.com/book/show/5907.The_Hobbit",
        "https://www.goodreads.com/work/editions/1540236",
    ] {
        let s = subject(uri, None, None);
        assert!(Books.applies(&s), "{uri}");
        let found = Books.lookup(&cx, &s).await.unwrap();
        assert_eq!(keys(&found), ["openlibrary:work:OL27482W"], "{uri}");
        assert!(
            found.facts.contains(&Fact::new("wikidata", "Q74287")),
            "{uri}"
        );
        assert_eq!(
            links(&found)[0],
            (
                "Open Library",
                "https://openlibrary.org/works/OL27482W",
                "wikidata"
            ),
            "{uri}"
        );
        assert_eq!(
            key_of(&found, "https://openlibrary.org/works/OL27482W"),
            Some("openlibrary:work:OL27482W")
        );
        assert!(!sites(&found).contains(&"Goodreads"), "{uri}");
    }
}

/// An item over its read's cap is no answer: the Goodreads page finds no work, and the lookup
/// succeeds rather than failing and coming back to read the same megabytes.
#[tokio::test]
async fn an_item_over_its_cap_is_no_answer() {
    let cx = cx(
        Recorded::with_too_large(&["action=wbgetentities"]),
        Config::default(),
    );
    let s = subject(
        "https://www.goodreads.com/book/show/5907.The_Hobbit",
        None,
        None,
    );
    let found = Books.lookup(&cx, &s).await.unwrap();
    assert!(found.keys.is_empty() && found.links.is_empty(), "{found:?}");
}

/// An edition's own Wikidata item, found by its ISBN however Wikidata hyphenates it (here its
/// ISBN-13 `978-0-441-00746-2`), names the work it is an edition of: the work's item gives the
/// book its author, genres, series and first publication, and its Wikipedia editions are links
/// of the work that join nothing. The recorded answers hold no search by the work's Open Library
/// ID, so only the edition's item reaches the work here.
#[tokio::test]
async fn an_isbn_reaches_its_editions_item_and_work() {
    let recorded = Recorded::new();
    let cx = cx(recorded.clone(), Config::default());
    let found = Books
        .lookup(&cx, &subject("isbn:9780441007462", None, None))
        .await
        .unwrap();
    assert_eq!(
        keys(&found),
        [
            "openlibrary:edition:OL3963678M",
            "openlibrary:work:OL27258W"
        ]
    );
    for fact in [
        Fact::new("wikidata_edition", "Q127162997"),
        Fact::new("wikidata", "Q662029"),
        Fact::new("author", "William Gibson"),
        Fact::new("genre", "cyberpunk novel"),
        Fact::new("series", "Sprawl trilogy"),
    ] {
        assert!(found.facts.contains(&fact), "{fact:?} {:?}", found.facts);
    }
    assert!(found
        .facts
        .iter()
        .any(|f| f.name == "first_published" && f.value.starts_with("1984")));
    let wikipedia: Vec<_> = found
        .links
        .iter()
        .filter(|l| l.site.starts_with("Wikipedia ("))
        .collect();
    assert_eq!(
        wikipedia[0].uri,
        "https://en.wikipedia.org/wiki/Neuromancer"
    );
    assert!(wikipedia
        .iter()
        .all(|l| l.key.is_none() && l.kind.as_deref() == Some("work")));
    assert_eq!(found.keep_stored, pinakes_core::also_on::Keep::Nothing);
    assert!(recorded
        .seen()
        .iter()
        .any(|u| u.contains("P212%3D978-0-441-00746-2")));
}
