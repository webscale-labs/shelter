//! The search over a wiki ([`crate::server::wiki_search`]).

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use jj_lib::backend::CommitId;
use sea_orm::ActiveValue::Set;
use shelter_proto::ObjectKind;
use shelter_testing::assert_contains;
use treat::search::SnippetPart;

use super::markdown::run_bun;
use super::objects::{COMMIT_TIME, Objects, change};
use super::subprojects::create_wiki;
use super::wiki::{Fixture, PARENT, WIKI, commit_nested, nested, pin};
use super::{push_pack, update};
use crate::AppState;
use crate::server::enums::ProjectVisibility;
use crate::server::project::Limits;
use crate::server::repo::page_text::{Document, ReadLimit, fold};
use crate::server::repo::pages::MAX_PAGES;
use crate::server::wiki::{self, VersionProblem, Wiki};
use crate::server::wiki_search::{self, Corpus, WikiMatch, WikiSearch, WikiSearchCoverage};

impl Fixture {
    async fn search_in(&self, version: &str, text: &str) -> WikiSearch {
        let found = wiki_search::search(&self.state, &self.bob, PARENT, version, text, 30);
        found.await.unwrap()
    }

    async fn search(&self, text: &str) -> WikiSearch {
        self.search_in("trunk", text).await
    }

    /// The addresses of the pages that match, the best first.
    async fn finds_pages(&self, text: &str) -> Vec<String> {
        let found = self.search(text).await;
        assert_eq!(found.total as usize, found.matches.len());
        found.matches.into_iter().map(|found| found.path).collect()
    }

    async fn first(&self, text: &str) -> WikiMatch {
        self.search(text).await.matches.into_iter().next().unwrap()
    }

    /// The texts of `commit`, as a search gets them.
    async fn corpus(&self, commit: &Bytes) -> Arc<Corpus> {
        let project = wiki::project_of(&self.state, &self.bob, PARENT)
            .await
            .unwrap();
        let wiki = Wiki::open(&self.state, &project).await.unwrap().unwrap();
        let commit = CommitId::from_bytes(commit);
        wiki_search::corpus(&self.state, &wiki, &commit, Some(&self.bob.id))
            .await
            .unwrap()
    }

    async fn push_wiki(&self, objects: Objects, old: Option<&Bytes>, new: &Bytes) {
        let bookmarks = vec![update("main", old, Some(new))];
        push_pack(&self.app, WIKI, objects.finish(), bookmarks).await;
    }
}

/// `text`, with `[` and `]` around the parts that match.
fn marked(parts: &[SnippetPart]) -> String {
    let part = |part: &SnippetPart| match part.matched {
        true => format!("[{}]", part.text),
        false => part.text.clone(),
    };
    parts.iter().map(part).collect()
}

#[tokio::test]
async fn a_title_comes_before_a_heading_and_a_heading_before_text() {
    let (f, _) = Fixture::with_files(&[
        (
            "a-text.md",
            "# One\n\nHow to install it. Install, install, install.\n",
        ),
        (
            "b-heading.md",
            "# Two\n\nFirst.\n\n## Install it\n\nSecond.\n",
        ),
        ("c-title.md", "# Install\n\nThird.\n"),
        ("d-longer.md", "# Installation\n\nFourth.\n"),
        ("install/other.md", "# Three\n\nFifth.\n"),
        ("none.md", "# Uninstall\n\nReinstall.\n"),
    ])
    .await;
    let pages = [
        "c-title",
        "d-longer",
        "b-heading",
        "install/other",
        "a-text",
    ];
    for _ in 0..3 {
        assert_eq!(f.finds_pages("install").await, pages);
    }
    // While the word is typed, also in another case.
    for typed in ["Ins", "INSTAL"] {
        let found = f.finds_pages(typed).await;
        assert_eq!(found[..2], ["c-title", "d-longer"], "{typed}");
        assert_eq!(found.len(), 5, "{typed}");
    }
    assert_eq!(f.finds_pages("installs").await, [""; 0]);
}

#[tokio::test]
async fn a_page_needs_all_words_and_those_in_a_row_come_first() {
    let (f, _) = Fixture::with_files(&[
        ("apart.md", "# A\n\nDraft one.\n\n## B\n\nA release.\n"),
        ("half.md", "# A\n\nOnly a draft.\n"),
        ("near.md", "# A\n\nA release that is a draft.\n"),
        ("row.md", "# A\n\nIt is a draft release.\n"),
    ])
    .await;
    assert_eq!(
        f.finds_pages("draft release").await,
        ["row", "near", "apart"]
    );
    // A word that comes twice counts once, and quotes and final punctuation don't matter.
    assert_eq!(
        f.finds_pages("“draft release”, draft?").await,
        ["row", "near", "apart"]
    );
    assert_eq!(f.finds_pages("draft nothing").await, [""; 0]);
    for empty in ["", "  \n"] {
        assert_eq!(f.finds_pages(empty).await, [""; 0]);
    }
}

#[tokio::test]
async fn pages_with_the_same_title_are_told_apart_by_their_address() {
    let (f, _) = Fixture::with_files(&[
        ("b/setup.md", "# Setup\n\nSame.\n"),
        ("a/setup.md", "# Setup\n\nSame.\n"),
        ("c/setup.md", "Same.\n"),
        ("README.md", "Same.\n"),
    ])
    .await;
    let found = f.search("setup").await.matches;
    let titles: Vec<_> = found
        .iter()
        .map(|page| (page.path.as_str(), marked(&page.title)))
        .collect();
    let title = || "[Setup]".to_owned();
    assert_eq!(
        titles,
        [
            ("a/setup", title()),
            ("b/setup", title()),
            ("c/setup", title())
        ]
    );
    assert_eq!(f.finds_pages("c setup").await, ["c/setup"]);
    let home = f.first("home").await;
    assert_eq!(
        (home.path.as_str(), marked(&home.title).as_str()),
        ("", "[Home]")
    );
}

#[tokio::test]
async fn code_is_found_as_it_is_written() {
    let text = "# Commands\n\nPropose a draft.\n\n## Drafts\n\n```sh\nshl pr --draft # not yet\n```\n\n\
                Call `Wiki::open_page(x)` of `src/server/wiki.rs` in v0.4.2.\n";
    let (f, _) = Fixture::with_files(&[("cli.md", text), ("z.md", "# Z\n\nshl pr draft\n")]).await;
    assert_eq!(f.finds_pages("shl pr --draft").await, ["cli"]);
    assert_eq!(f.finds_pages("`shl pr --dr").await, ["cli"]);
    assert_eq!(f.finds_pages("shl pr draft").await, ["cli", "z"]);
    for query in [
        "Wiki::open",
        "wiki::",
        "page",
        "server/wiki.rs",
        "wiki.rs",
        "0.4.2",
        "v0.4",
        "open_page(x)",
    ] {
        assert_eq!(f.finds_pages(query).await, ["cli"], "{query}");
    }
    for query in ["raft", "erver", "aft"] {
        assert_eq!(f.finds_pages(query).await, [""; 0], "{query}");
    }
    let found = f.first("shl pr --draft").await;
    assert_eq!(found.heading.unwrap().anchor, "drafts");
    assert_eq!(
        marked(&found.text),
        "[shl] [pr] [--draft] # not yet Call Wiki::open_page(x) of src/server/wiki.rs in v0.4.2."
    );
}

#[tokio::test]
async fn letters_match_in_every_form_that_unicode_has() {
    let (f, _) = Fixture::with_files(&[
        ("de.md", "# Größe der STRASSE\n"),
        (
            "fr.md",
            "# Re\u{301}sume\u{301} e\u{301}te\u{301}\n\nL’été.\n",
        ),
        ("ja.md", "# 日本語の検索\n"),
        ("ko.md", "# 한국어 문서\n"),
        ("ru.md", "# Ёлка\n"),
        ("tr.md", "# İstanbul\n"),
        ("wide.md", "# Ｆｕｌｌ ﬁle\n"),
    ])
    .await;
    for (query, page, title) in [
        ("grösse straße", "de", "[Größe] der [STRASSE]"),
        ("GRO", "de", "[Grö]ße der STRASSE"),
        ("grös", "de", "[Größ]e der STRASSE"),
        ("résumé", "fr", "[Re\u{301}sume\u{301}] e\u{301}te\u{301}"),
        ("RESUM", "fr", "[Re\u{301}sum]e\u{301} e\u{301}te\u{301}"),
        ("l'ete", "fr", "Re\u{301}sume\u{301} e\u{301}te\u{301}"),
        ("検索", "ja", "日本語の[検索]"),
        ("한국", "ko", "[한국]어 문서"),
        ("елка", "ru", "[Ёлка]"),
        ("istan", "tr", "[İstan]bul"),
        ("full file", "wide", "[Ｆｕｌｌ] [ﬁle]"),
    ] {
        let found = f.search(query).await.matches;
        let found: Vec<_> = found
            .iter()
            .map(|found| (&*found.path, marked(&found.title)))
            .collect();
        assert_eq!(found, [(page, title.to_owned())], "{query}");
    }
}

#[tokio::test]
async fn a_match_shows_its_heading_and_a_piece_of_plain_text() {
    let filler = "nothing to see here ".repeat(30);
    let text = format!(
        "<!-- hidden needle -->\n# The *guide*\n\nIntro <b>needles</b>.\n\n## Same\n\n{filler}\n\n\
         ## Same\n\n{filler} a <script>alert(1)</script> needle in [hay](https://url.example/needles) \
         {filler}\n\n> ### Quoted & more\n>\n> thread\n\n[defined]: https://definition.example\n"
    );
    let (f, _) = Fixture::with_files(&[("guide.md", &text)]).await;
    let found = f.first("needle hay").await;
    assert_eq!(marked(&found.title), "The guide");
    let heading = found.heading.unwrap();
    assert_eq!(
        (marked(&heading.text).as_str(), heading.anchor.as_str()),
        ("Same", "same-1")
    );
    let text = marked(&found.text);
    // Markup of the page is text of the snippet.
    assert_contains(
        &text,
        " a <script>alert(1)</script> [needle] in [hay] nothing",
    );
    assert!(text.starts_with('…') && text.ends_with('…'), "{text}");
    assert!(text.chars().count() < 200, "{text}");

    // Below the title there is no other heading.
    let intro = f.first("intro").await;
    assert_eq!(
        (intro.heading, marked(&intro.text).as_str()),
        (None, "[Intro] <b>needles</b>.")
    );
    let quoted = f.first("quoted").await.heading.unwrap();
    assert_eq!(
        (marked(&quoted.text).as_str(), &*quoted.anchor),
        ("[Quoted] & more", "quoted--more")
    );
    // What the page doesn't show isn't found.
    for hidden in ["hidden", "url.example", "definition", "defined"] {
        assert_eq!(f.finds_pages(hidden).await, [""; 0], "{hidden}");
    }
}

/// A heading can be as long as its file, and many pages can be the same file.
#[tokio::test]
async fn an_answer_has_no_long_anchor() {
    let text = format!("# Title\n\n## Needle {}\n\ntext\n", "long ".repeat(1_000));
    let (f, _) = Fixture::with_files(&[("guide.md", &text)]).await;
    let heading = f.first("needle").await.heading.unwrap();
    assert!(marked(&heading.text).starts_with("[Needle] long"));
    assert_eq!(heading.anchor, "");
}

/// Many links that share a long definition take no more memory or time than the text has.
#[test]
fn links_of_one_long_definition_parse_in_no_time() {
    let definition = format!("[a]: http://x/{}\n\n", "b".repeat(500_000));
    let source = definition + &"[a] x\n\n".repeat(70_000);
    let start = shelter_testing::thread_time();
    let document = Document::parse(&source, 4 << 20).unwrap();
    assert!(document.memory() < source.len());
    assert!(shelter_testing::thread_time() - start < Duration::from_secs(2));
}

/// The IDs of the headings, and whether the file has a title, are those of `markdown.tsx`.
#[test]
fn anchors_and_titles_are_those_of_the_page() {
    let texts = [
        "|a|b|\n|-|-|\n|1|2|\n---\n\n# After\n\nx\n---\n",
        "|a|\n|-|\n---\nx\n",
        "> |a|\n> |-|\n> ---  \n# After\n",
        "a|b\n---\n\n# After\n",
        "# A `b  c` *d*_e_ __f__\n\n## A b--c d_e_ f\n\n## A b--c d_e_ f\n",
        "Setext\ntwo lines\n===\n\nOther\n---\n\n### Closed ###\n\n####\n\n#### \n",
        "# [link](a.md \"title\") ![image](b.png) [ref][name] [undefined] <https://x.example/y>\n",
        "# [ref][name] [name][] ![name] ~one~ &Dcaron; &nope;\n\n[name]: a.md\n",
        "## Größe & Ω — 日本語 ½ ① a\u{301} 🎉 x\n\n## &amp; &eacute; &mdash; &#233; \\* \\_\n",
        "> # In a quote\n\n- # In a list\n\n  text\n\n1. ## In another\n",
        "<!-- a comment -->\n\n<!--\ntwo\n-->\n# After comments\n",
        "[definition]: x.md\n\n# After a definition\n",
        "<div>\n# in html\n</div>\n\n# After HTML\n",
        "text\n\n# After text\n",
        "```\n# code\n```\n\n    # code\n\n# After code <b>x</b> <!-- y --> ~~z~~\n",
        "---\ntitle: front matter\n---\n\n# After front matter\n",
        "| # a | b |\n| - | - |\n| c | d |\n\n# After | a table\n",
        "#no heading\n\n   # Indented\n\n# İ ẞ ς Σ\n",
        "",
    ];
    let ours: Vec<_> = texts
        .iter()
        .map(|text| {
            let document = Document::parse(text, 1 << 20).unwrap();
            let anchors: Vec<_> = (1..document.sections())
                .map(|at| document.anchor(at))
                .collect();
            serde_json::json!([anchors, document.title().is_some()])
        })
        .collect();
    let program = r#"
        import { createElement } from "react";
        import { renderToStaticMarkup } from "react-dom/server";
        const { Markdown, hasTitle } = await import("./src/components/markdown.tsx");
        const { readMarkdown } = await import("./src/lib/markdown.ts");
        const resolve = () => null;
        const page = (text) => {
          const props = { text, resolveLink: resolve, resolveImage: resolve, anchorPrefix: "doc-" };
          const html = renderToStaticMarkup(createElement(Markdown, props));
          const ids = [...html.matchAll(/<h\d[^>]* id="doc-([^"]*)"/g)].map((match) => match[1]);
          return [ids, hasTitle(readMarkdown(text))];
        };
        console.log(JSON.stringify((await Bun.stdin.json()).map(page)));
    "#;
    let page: Vec<serde_json::Value> =
        serde_json::from_value(run_bun(program, &serde_json::json!(texts))).unwrap();
    for ((text, ours), page) in texts.iter().zip(ours).zip(page) {
        assert_eq!(ours, page, "{text}");
    }
}

/// A commit with a file that has a conflict, one that is binary, and one that is too large.
#[tokio::test]
async fn a_page_that_is_no_text_is_found_by_its_name() {
    let limits = Limits {
        max_file_text: 1000,
        ..Limits::default()
    };
    let f = Fixture::with_limits(limits).await;
    f.configure(|row| row.trunk_merge_no_conflicts = Set(false))
        .await;
    create_wiki(&f.state, PARENT).await;
    let mut objects = Objects::new();
    let large = format!("# Word\n{}", "word ".repeat(200));
    let fits = &large[..1000];
    let dense = "#\n".repeat(400);
    let [base, left, right] = ["base\n", "word\n", "words\n"].map(|text| {
        let files = [
            ("conflict-page.md", text),
            ("binary-page.md", "word\0"),
            ("large-page.md", &large),
            ("fits-page.md", fits),
            ("dense-page.md", &dense),
        ];
        nested(&mut objects, &files)
    });
    let tree = objects.tree_entries(&[
        ("40000", ".jjconflict-base-0", &base),
        ("40000", ".jjconflict-side-0", &left),
        ("40000", ".jjconflict-side-1", &right),
    ]);
    let trees = [&left, &base, &right].map(hex::encode).join(" ");
    let commit = objects.commit_with(
        1,
        &[],
        &tree,
        COMMIT_TIME,
        &format!("jj:trees {trees}\n"),
        "conflicted",
    );
    f.push_wiki(objects, None, &commit).await;

    assert_eq!(f.finds_pages("word").await, ["fits-page"]);
    let found = f.search("page").await;
    let pages: Vec<_> = found
        .matches
        .iter()
        .map(|page| marked(&page.title))
        .collect();
    assert_eq!(
        pages,
        [
            "Binary [page]",
            "Conflict [page]",
            "Dense [page]",
            "Large [page]",
            "Word"
        ]
    );
    assert!(
        found.matches[..4]
            .iter()
            .all(|page| page.text.is_empty() && page.heading.is_none())
    );
    let coverage = WikiSearchCoverage {
        pages: 1,
        unreadable: 4,
        ..Default::default()
    };
    assert_eq!(found.coverage, coverage);
}

#[tokio::test]
async fn the_size_of_all_pages_is_limited() {
    let limits = Limits {
        wiki_search_bytes: 2500,
        ..Limits::default()
    };
    let f = Fixture::with_limits(limits).await;
    create_wiki(&f.state, PARENT).await;
    let page = format!("# Title\n\n{}", "word ".repeat(200));
    let files = [
        ("a/deep.md", &*page),
        ("b.md", &page),
        ("c.md", &page),
        ("d.md", &page),
    ];
    let mut objects = Objects::new();
    let commit = commit_nested(&mut objects, 1, &[], &files);
    f.push_wiki(objects, None, &commit).await;
    // The pages nearest to the root come first, and the others are found by name.
    assert_eq!(f.finds_pages("word").await, ["b", "c"]);
    assert_eq!(f.finds_pages("deep").await, ["a/deep"]);
    let coverage = WikiSearchCoverage {
        pages: 2,
        unread: 2,
        limit: Some(ReadLimit::Size),
        ..Default::default()
    };
    assert_eq!(f.search("d").await.coverage, coverage);
    assert!(Arc::ptr_eq(
        &f.corpus(&commit).await,
        &f.corpus(&commit).await
    ));
}

/// Without time, each search reads one more page.
#[tokio::test]
async fn a_search_goes_on_where_the_time_ended_the_last_one() {
    let limits = Limits {
        wiki_search_time: Duration::ZERO,
        ..Limits::default()
    };
    let f = Fixture::with_limits(limits).await;
    create_wiki(&f.state, PARENT).await;
    let mut objects = Objects::new();
    // The binary file takes a search too, but only one.
    let files = [
        ("a.md", "word a\n"),
        ("b.md", "word\0"),
        ("c.md", "word c\n"),
        ("d.md", "word d\n"),
    ];
    let commit = commit_nested(&mut objects, 1, &[], &files);
    f.push_wiki(objects, None, &commit).await;
    let time = Some(ReadLimit::Time);
    for (pages, unread, limit) in [
        (1, 3, time),
        (1, 2, time),
        (2, 1, time),
        (3, 0, None),
        (3, 0, None),
    ] {
        let found = f.search("word").await;
        assert_eq!((found.coverage.pages, found.coverage.limit), (pages, limit));
        assert_eq!((found.total, found.coverage.unread), (pages, unread));
    }
}

#[tokio::test]
async fn the_number_of_pages_is_limited() {
    let names: Vec<_> = (0..=MAX_PAGES)
        .map(|page| format!("page-{page:04}.md"))
        .collect();
    let files: Vec<_> = names.iter().map(|name| (name.as_str(), "same\n")).collect();
    let (f, _) = Fixture::with_files(&files).await;
    let found = f.search("same").await;
    assert_eq!((found.total as usize, found.matches.len()), (MAX_PAGES, 30));
    assert_eq!(
        (found.coverage.pages as usize, found.coverage.more),
        (MAX_PAGES, true)
    );
    assert_eq!(found.coverage.limit, None);
}

#[tokio::test]
async fn a_change_shows_at_once_and_only_in_its_version() {
    let long = "same ".repeat(50);
    let old = [
        ("README.md", "# Home\n\nold word\n"),
        ("same.md", &*long),
        ("gone.md", "gone\n"),
    ];
    let (f, first) = Fixture::with_files(&old).await;
    f.publish("v1", pin("main")).await;
    f.publish(
        "fixed",
        serde_json::json!({ "kind": "change", "name": "main" }),
    )
    .await;
    assert_eq!(f.finds_pages("old").await, [""]);
    let before = f.corpus(&first).await;

    let mut objects = Objects::new();
    let new = [("README.md", "# Home\n\nnew word\n"), ("same.md", &*long)];
    let second = commit_nested(&mut objects, 2, &[&first], &new);
    f.push_wiki(objects, Some(&first), &second).await;
    assert_eq!(f.finds_pages("old").await, [""; 0]);
    assert_eq!(f.finds_pages("gone").await, [""; 0]);
    assert_eq!(marked(&f.first("word").await.text), "new [word]");
    // The release and the change that show the first commit still do.
    for version in ["fixed", &change(1)] {
        let found = f.search_in(version, "word").await;
        assert_eq!(marked(&found.matches[0].text), "old [word]", "{version}");
        assert_eq!(found.version.requested, version);
    }
    assert_eq!(
        marked(&f.search_in("v1", "word").await.matches[0].text),
        "new [word]"
    );

    // The file that both commits have was read once.
    let after = f.corpus(&second).await;
    let documents = |corpus: &Corpus| {
        corpus
            .files()
            .filter_map(|(_, file)| file.document)
            .collect::<Vec<_>>()
    };
    let (before, after) = (documents(&before), documents(&after));
    let shared = after
        .iter()
        .filter(|new| before.iter().any(|old| Arc::ptr_eq(old, new)));
    assert_eq!((before.len(), after.len(), shared.count()), (3, 2, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn searches_at_once_read_a_commit_once() {
    let files: Vec<_> = (0..50)
        .map(|page| (format!("p{page}.md"), "word ".repeat(500)))
        .collect();
    let files: Vec<_> = files
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let (f, commit) = Fixture::with_files(&files).await;
    // One that goes away leaves the reading to the others.
    let gone = tokio::time::timeout(Duration::from_micros(500), f.corpus(&commit));
    let (_, a, b, c, d) = tokio::join!(
        gone,
        f.corpus(&commit),
        f.corpus(&commit),
        f.corpus(&commit),
        f.corpus(&commit),
    );
    for other in [&b, &c, &d, &f.corpus(&commit).await] {
        assert!(Arc::ptr_eq(&a, other));
    }
    let memory = f.project().await.caches().wiki_texts.memory();
    assert_eq!(memory, a.memory());
}

#[tokio::test]
async fn the_texts_that_are_kept_stay_within_their_memory() {
    let page = |word: &str| format!("{word} ").repeat(1000);
    let mut objects = Objects::new();
    let mut commits: Vec<Bytes> = Vec::new();
    for seed in 1..=6 {
        let parents: Vec<&Bytes> = commits.last().into_iter().collect();
        let text = page(&format!("word{seed}"));
        let commit = commit_nested(&mut objects, seed, &parents, &[("a.md", &text)]);
        commits.push(commit);
    }
    let limits = Limits {
        wiki_text_cache_bytes: 30_000,
        ..Limits::default()
    };
    let f = Fixture::with_limits(limits).await;
    create_wiki(&f.state, PARENT).await;
    f.push_wiki(objects, None, commits.last().unwrap()).await;
    let project = f.project().await;
    let texts = &project.caches().wiki_texts;
    let mut kept = Vec::new();
    for commit in &commits {
        kept.push(f.corpus(commit).await);
        assert!(texts.memory() <= 30_000);
    }
    // The last two fit, and the first ones are read again.
    assert_eq!(texts.memory(), kept[4].memory() + kept[5].memory());
    assert!(Arc::ptr_eq(&kept[5], &f.corpus(&commits[5]).await));
    assert!(!Arc::ptr_eq(&kept[0], &f.corpus(&commits[0]).await));
}

#[tokio::test]
async fn a_private_wiki_and_a_missing_one_look_the_same_to_an_outsider() {
    let (f, commit) = Fixture::with_files(&[("secret.md", "secret\n")]).await;
    f.configure(|row| row.visibility = Set(ProjectVisibility::Private))
        .await;
    // Also while the texts are kept for others.
    let found = wiki_search::search(&f.state, &f.contributor, PARENT, "trunk", "secret", 5).await;
    assert_eq!(found.unwrap().total, 1);
    let refused = async |path: &str, version: &str| {
        let found = wiki_search::search(&f.state, &f.bob, path, version, "secret", 5).await;
        let err = found.unwrap_err();
        (err.code, err.message)
    };
    let (code, absent) = refused("nea/absent", "trunk").await;
    assert_eq!(code, "project_not_found");
    let commit = hex::encode(&commit);
    for path in [PARENT, WIKI] {
        for version in ["trunk", "nothing", &commit] {
            let (code, message) = refused(path, version).await;
            assert_eq!(code, "project_not_found");
            assert_eq!(message, absent.replace("nea/absent", path));
        }
    }
}

#[tokio::test]
async fn a_version_without_a_commit_has_no_matches() {
    let (f, _) = Fixture::with_files(&[("a.md", "word\n")]).await;
    for (version, problem) in [
        ("nothing", VersionProblem::Unknown),
        ("tag:v9", VersionProblem::Unknown),
    ] {
        let found = f.search_in(version, "word").await;
        assert_eq!(found.version.problem, Some(problem));
        assert_eq!((found.matches, found.total), (vec![], 0));
        assert_eq!(found.coverage, WikiSearchCoverage::default());
    }
    let bare = Fixture::with_limits(Limits::default()).await;
    let search =
        async || wiki_search::search(&bare.state, &bare.bob, PARENT, "latest", "word", 5).await;
    assert_eq!(search().await.unwrap_err().code, "wiki_not_found");
    create_wiki(&bare.state, PARENT).await;
    assert_eq!(
        search().await.unwrap().version.problem,
        Some(VersionProblem::NoPages)
    );
}

#[tokio::test]
async fn a_hostile_query_is_refused_or_harmless() {
    let text = format!("{} {}", "a".repeat(100_000), "a b ".repeat(50_000));
    let (f, _) = Fixture::with_files(&[("a.md", &text)]).await;
    let refused = async |text: &str| {
        let found = wiki_search::search(&f.state, &f.bob, PARENT, "trunk", text, 30).await;
        found.unwrap_err().code
    };
    assert_eq!(refused(&"a".repeat(129)).await, "bad_query");
    assert_eq!(refused(&"a ".repeat(100_000)).await, "bad_query");
    // A character that is folded to four words, and others that make most of them new.
    let words: String = ('\u{4e00}'..)
        .take(64)
        .map(|char| format!("{char}\u{fdfa}"))
        .collect();
    assert_eq!(refused(&words).await, "bad_query");
    assert_eq!(f.finds_pages(&"a".repeat(128)).await, ["a"]);
    assert_eq!(
        f.finds_pages(&format!("{}b", "a".repeat(127))).await,
        [""; 0]
    );
    assert_eq!(f.finds_pages(&"a b ".repeat(32)).await, ["a"]);
    for odd in ["\"", "`", "--", "*", "%_", "\0", "\u{301}", "[a-z]+"] {
        assert_eq!(f.finds_pages(odd).await, [""; 0], "{odd:?}");
    }
    let limit = wiki_search::search(&f.state, &f.bob, PARENT, "trunk", "a", usize::MAX).await;
    assert_eq!(limit.unwrap().matches.len(), 1);
}

/// Files that take a naive reader quadratic time, a deep stack, or much memory.
#[tokio::test]
async fn hostile_pages_are_searched_within_the_limits() {
    const FOLDERS: usize = 100;
    let size = Limits::default().max_file_text - 16;
    let full = |piece: &str| {
        let mut text = piece.repeat(size / piece.len());
        text.push_str("\n\nneedle\n");
        text
    };
    let deep = format!("{}/needle", vec!["d"; FOLDERS].join("/"));
    let pieces = [
        ("quotes.md", ">"),
        ("lists.md", "- "),
        ("brackets.md", "["),
        ("links.md", "[a]("),
        ("references.md", "[a][b]"),
        ("stars.md", "*a **b "),
        ("ticks.md", "`` ` "),
        ("comments.md", "<!--"),
        ("tags.md", "<a "),
        ("cells.md", "|a"),
        ("line.md", "needles"),
        ("headings.md", "# a\n"),
        ("long-letters.md", "\u{fdfa}"),
        ("entities.md", "&#1;"),
        ("breaks.md", "a\n"),
        ("spaces.md", " \t"),
    ];
    let texts: Vec<_> = pieces
        .iter()
        .map(|(name, piece)| (*name, full(piece)))
        .collect();
    let mut objects = Objects::new();
    let mut tree = nested(&mut objects, &[("needle.md", "# Deep\n\nneedle\n")]);
    for _ in 1..FOLDERS {
        tree = objects.tree_entries(&[("40000", "d", &tree)]);
    }
    let blobs: Vec<_> = texts
        .iter()
        .map(|(name, text)| (*name, objects.raw(ObjectKind::File, text.as_bytes())))
        .collect();
    let mut entries: Vec<_> = blobs
        .iter()
        .map(|(name, id)| ("100644", *name, &id[..]))
        .collect();
    entries.push(("40000", "d", &tree));
    let root = objects.tree_entries(&entries);
    let commit = objects.commit(1, &[], &root, "hostile");
    let f = Fixture::with_limits(Limits::default()).await;
    create_wiki(&f.state, PARENT).await;
    f.push_wiki(objects, None, &commit).await;
    // The time depends on the machine, so go on until all is read.
    while f.search("needle").await.coverage.limit == Some(ReadLimit::Time) {}
    let found = f.search("needle").await;
    assert_eq!(found.matches[0].path, deep);
    assert_eq!(found.coverage.limit, None);
    let long = found
        .matches
        .iter()
        .find(|page| page.path == "line")
        .unwrap();
    assert!(marked(&long.text).chars().count() < 1000);
    let read: usize = texts.iter().map(|(_, text)| text.len()).sum();
    assert!(f.corpus(&commit).await.memory() < 4 * read);
}

/// Pages whose parser takes quadratic time before its first event: minutes for each.
#[tokio::test]
async fn a_page_that_stalls_its_parser_is_found_by_its_name() {
    let depth = 200_000;
    let stalls = format!(
        "{}```\n{}needle\n",
        "- ".repeat(depth),
        "\n".repeat(2 * depth)
    );
    let files = [
        ("a-stall.md", stalls.as_str()),
        ("b.md", "# Page\n\nneedle\n"),
        ("needle.md", stalls.as_str()),
    ];
    let f = Fixture::with_limits(Limits {
        wiki_search_time: Duration::from_secs(1),
        wiki_page_time: Duration::from_millis(500),
        ..Limits::default()
    })
    .await;
    create_wiki(&f.state, PARENT).await;
    let mut objects = Objects::new();
    let commit = commit_nested(&mut objects, 1, &[], &files);
    f.push_wiki(objects, None, &commit).await;
    let search = async |text: &str| {
        let start = Instant::now();
        let found = f.search(text).await;
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
        found
    };
    let mut found = search("needle").await;
    while found.coverage.limit == Some(ReadLimit::Time) {
        found = search("needle").await;
    }
    let pages: Vec<_> = found
        .matches
        .iter()
        .map(|page| page.path.as_str())
        .collect();
    assert_eq!(pages, ["needle", "b"]);
    let coverage = WikiSearchCoverage {
        pages: 1,
        unreadable: 2,
        ..Default::default()
    };
    assert_eq!(found.coverage, coverage);
    // It isn't tried again.
    let read = f.corpus(&commit).await;
    f.search("page").await;
    assert!(Arc::ptr_eq(&read, &f.corpus(&commit).await));
}

#[test]
fn projects_never_share_the_texts_of_a_commit() {
    use crate::server::storage::ProjectId;
    use crate::server::wiki_search::WikiTexts;

    let texts = WikiTexts::new(1000);
    let commit = CommitId::from_bytes(&[1; 20]);
    let cell = |project: u8| {
        texts
            .cell(&(ProjectId::new([project; 16]), commit.clone()))
            .0
    };
    assert!(Arc::ptr_eq(&cell(1), &cell(1)));
    assert!(!Arc::ptr_eq(&cell(1), &cell(2)));
}

/// Words with the frequencies of ordinary text, always the same ones.
struct Prose {
    state: u64,
    words: Vec<String>,
}

impl Prose {
    fn new() -> Self {
        let syllables = [
            "re", "con", "pro", "ject", "form", "er", "ing", "tion", "load", "set", "in", "stall",
            "per", "mis", "sion", "de", "ploy", "ment", "a", "to", "ver", "base", "com", "mit",
        ];
        let mut prose = Self {
            state: 7,
            words: Vec::new(),
        };
        for _ in 0..4000 {
            let word = (0..1 + prose.below(3))
                .map(|_| syllables[prose.below(24)])
                .collect();
            prose.words.push(word);
        }
        prose
    }

    fn below(&mut self, limit: usize) -> usize {
        self.state = self
            .state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (self.state >> 33) as usize % limit
    }

    fn sentence(&mut self, words: usize) -> String {
        let mut sentence = String::new();
        for _ in 0..words {
            let common = self.below(self.words.len()) + 1;
            let word = self.below(common);
            write!(sentence, "{} ", self.words[word]).unwrap();
        }
        sentence.truncate(sentence.trim_end().len());
        sentence[..1].make_ascii_uppercase();
        sentence
    }

    /// A page of about 8 KiB.
    fn page(&mut self) -> String {
        let mut page = format!("# {}\n\n", self.sentence(3));
        for _ in 0..8 {
            write!(page, "## {}\n\n", self.sentence(4)).unwrap();
            for _ in 0..2 {
                let text = [self.sentence(15), self.sentence(20), self.sentence(12)].join(". ");
                write!(page, "{text}. See [`{}`](other.md).\n\n", self.sentence(1)).unwrap();
            }
            write!(
                page,
                "- {}\n- **{}**\n\n",
                self.sentence(6),
                self.sentence(8)
            )
            .unwrap();
            write!(
                page,
                "```sh\nshl {} --{}\n```\n\n",
                self.sentence(2),
                self.sentence(1)
            )
            .unwrap();
        }
        page
    }
}

/// `cargo nextest run --release --bin shelter-server --run-ignored only --no-capture tests::wiki_search::measure`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, not a check"]
async fn measure_a_wiki_of_500_pages() {
    let mut prose = Prose::new();
    let mut pages: Vec<_> = (0..500)
        .map(|page| {
            (
                format!("area-{}/topic-{}/page-{page}.md", page % 10, page % 50),
                prose.page(),
            )
        })
        .collect();
    let size: usize = pages.iter().map(|(_, text)| text.len()).sum();
    println!("500 pages, {} KiB of Markdown", size >> 10);
    let files = |pages: &[(String, String)], objects: &mut Objects, seed, parents: &[&Bytes]| {
        let files: Vec<_> = pages
            .iter()
            .map(|(name, text)| (&**name, &**text))
            .collect();
        commit_nested(objects, seed, parents, &files)
    };
    let word = fold(&prose.words[40]);
    let long = prose.words.iter().find(|word| word.len() > 9).unwrap();
    let typed = format!("{long} --{word}");
    for round in 1..=3 {
        let f = Fixture::with_limits(Limits::default()).await;
        create_wiki(&f.state, PARENT).await;
        let mut objects = Objects::new();
        let first = files(&pages, &mut objects, 1, &[]);
        f.push_wiki(objects, None, &first).await;
        let timed_in = async |state: &AppState, what: &str, text: &str| {
            let start = Instant::now();
            let found = wiki_search::search(state, &f.bob, PARENT, "trunk", text, 30)
                .await
                .unwrap();
            let took = start.elapsed().as_secs_f64() * 1000.0;
            println!(
                "round {round}: {what} {text:?}: {took:.1} ms, {} pages",
                found.total
            );
        };
        let timed = async |what: &str, text: &str| timed_in(&f.state, what, text).await;
        // A server that has just started has loaded nothing of the project.
        let restarted = f.store.state(Limits::default()).await;
        timed_in(&restarted, "first after a start", &word).await;
        // As after opening a page of the wiki.
        wiki::view(&f.state, &f.bob, PARENT, "trunk", "")
            .await
            .unwrap();
        timed("first", &word).await;
        for _ in 0..3 {
            timed("repeated", &word).await;
        }
        for end in 1..=typed.len() {
            timed("typed", &typed[..end]).await;
        }
        let memory = f.project().await.caches().wiki_texts.memory();
        println!("round {round}: one commit takes {} KiB", memory >> 10);
        pages[250].1.push_str("\n\nChanged.\n");
        let mut objects = Objects::new();
        let second = files(&pages, &mut objects, 2, &[&first]);
        f.push_wiki(objects, Some(&first), &second).await;
        timed("after a commit", &word).await;
        timed("repeated", &word).await;
    }
}
