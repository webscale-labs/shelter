//! How the web client shows Markdown (`src/lib/markdown.ts`, `src/components/markdown.tsx`), and
//! other work of a page that must not grow faster than its text: every page of the server waits
//! for the one that is being rendered.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

/// Runs `program` in the root of the repository, in Bun as the server does, and gives the JSON that
/// it prints. `input` is its standard input.
pub(super) fn run_bun(program: &str, input: &Value) -> Value {
    serde_json::from_slice(&run(
        "bun",
        &["--eval", program],
        &serde_json::to_vec(input).unwrap(),
    ))
    .unwrap()
}

/// The programs take seconds. Without the limits that these tests are about, some take minutes.
fn run(command: &str, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = Command::new("timeout")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")))
        .args(["60", command])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("failed to execute {command}: {err}"));
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{command}: {}", output.status);
    output.stdout
}

/// Renders each text of the standard input, and prints its HTML.
const RENDER: &str = r#"
    import { createElement } from "react";
    import { renderToStaticMarkup } from "react-dom/server";
    import { Markdown } from "./src/components/markdown.tsx";
    let input = "";
    for await (const chunk of process.stdin.setEncoding("utf8")) input += chunk;
    const page = (text) =>
      renderToStaticMarkup(
        createElement(Markdown, { text, resolveLink: (url) => url, resolveImage: (url) => url, anchorPrefix: "doc-" }),
      );
    console.log(JSON.stringify(JSON.parse(input).map(page)));
"#;

fn render(texts: &[String]) -> Vec<String> {
    serde_json::from_value(run_bun(RENDER, &json!(texts))).unwrap()
}

const REASON: &str = "This is shown as plain text, because";

/// Whether the page shows `text` as it is, and says why.
fn is_plain(html: &str, text: &str) -> bool {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;");
    html.contains(REASON) && html.contains(&format!("{escaped}</pre>"))
}

fn fill(unit: &str, size: usize) -> String {
    unit.repeat(size / unit.len())
}

/// Texts on which the parser took time that grew with the square of their length, or that nest so
/// deep that rendering them ran out of stack.
fn hostile(size: usize) -> Vec<(&'static str, String)> {
    let half = size / 2;
    vec![
        ("emphasis", fill("*a_", size)),
        ("strikethrough", fill("a~~ ", size)),
        ("a long run", "*".repeat(half) + "a" + &"*".repeat(half)),
        ("links without an end", fill("[a](", size)),
        ("titles without an end", fill("[a](b (c ", size)),
        ("many links", fill("[a](b) ", size)),
        ("brackets", "[".repeat(half) + &"]".repeat(half)),
        ("brackets after code", fill("`a`]", size)),
        ("brackets after addresses", fill("]a@b.cb", size)),
        (
            "nested images",
            "![".repeat(size / 6) + &"](b)".repeat(size / 6),
        ),
        ("comments", fill("a<!--", size)),
        ("a long host", format!("www.{}.b.c!", "a".repeat(size))),
        ("hosts that are none", fill("www._-", size)),
        (
            "parentheses after a URL",
            format!("http://a.b/{}", ")".repeat(size)),
        ),
        (
            "entities after a URL",
            format!("http://a.b/{}", fill("&a;", size)),
        ),
        ("ordered lists", fill("1. ", size)),
        ("bullet lists", fill("- ", size) + "a"),
        ("quotes", ">".repeat(size)),
        (
            "a deep list with empty lines",
            fill("- ", 90) + "a" + &"\n".repeat(size),
        ),
        ("a link definition", "[".to_owned() + &fill("\na", size)),
        (
            "a title of a link definition",
            "[a]: b \"".to_owned() + &fill("\na", size),
        ),
        (
            "space before a table",
            format!("x\ny|\n{}x", " ".repeat(size)),
        ),
        (
            "emphasis over a quote",
            format!(">*{}a*", fill("a\n>", size)),
        ),
    ]
}

/// A document of many sections with everything that Markdown has.
fn long_document(size: usize) -> String {
    let mut text = String::new();
    for index in 0.. {
        if text.len() >= size {
            break;
        }
        text += &format!(
            "## Section {index}\n\n\
             Some *text* with **strong _nested_ words**, `code`, a [link](page-{index}.md \"title\"), \
             ![an image](image.png), https://example.com/a_(b)?c=d;e, <b>HTML</b> &amp; a note \\* that \
             goes on\nover two lines  \nwith a break, as in any page that people write by hand. Most of \
             a page is text like this sentence, which has no markup at all, and goes on for a while \
             before the next one starts.\n\n\
             - [x] done\n- one\n  - two\n    1. three\n\n      more of three\n\n\
             > A quote\n> of two lines\n\n| Name | Value |\n| - | - |\n| `a` | b \\| c |\n| d | *e* |\n\n\
             ```rust\nfn main() {{ let x = [[0; 2]; 2]; }}\n```\n\n[definition]: https://example.com\n\n"
        );
    }
    text
}

/// The HTML of each of `texts`, without the attributes that only style it.
fn render_bare(texts: &[&str]) -> Vec<String> {
    let texts: Vec<String> = texts.iter().map(|text| (*text).to_owned()).collect();
    let styling = regex::Regex::new(
        r#" (?:class|data-slot|loading)="[^"]*"|</?(?:span|div)(?: [^>]*)?>|</?tbody>"#,
    )
    .unwrap();
    let pages = render(&texts);
    pages
        .iter()
        .map(|html| styling.replace_all(html, "").into_owned())
        .collect()
}

fn assert_renders(cases: &[(&str, &str)]) {
    let texts: Vec<&str> = cases.iter().map(|(text, _)| *text).collect();
    for ((text, expected), html) in cases.iter().zip(render_bare(&texts)) {
        assert_eq!(html, *expected, "{text:?}");
    }
}

#[test]
fn brackets_are_text_unless_they_have_an_address() {
    assert_renders(&[
        (
            "arr[0] and map[key][1], [WIP] Please",
            "<p>arr[0] and map[key][1], [WIP] Please</p>",
        ),
        (
            "[the docs][ref], [ref][], [Ref] and [no][such]\n\n[ref]: https://a.example/?a&amp;b \"Title\"",
            "<p><a href=\"https://a.example/?a&amp;b\" title=\"Title\">the docs</a>, \
             <a href=\"https://a.example/?a&amp;b\" title=\"Title\">ref</a>, \
             <a href=\"https://a.example/?a&amp;b\" title=\"Title\">Ref</a> and [no][such]</p>",
        ),
        (
            "## [1.2.0]\n\n> [1.2.0]: https://a.example",
            "<h2 id=\"doc-120\"><a href=\"https://a.example\">1.2.0</a></h2><blockquote></blockquote>",
        ),
        (
            "![*An* image][pic]\n\n[pic]: a\\_b.png",
            "<p><img src=\"a_b.png\" alt=\"An image\"/></p>",
        ),
        (
            "[see [1] here](a.md) and [![badge]][ci]\n\n[badge]: b.svg\n[ci]: c",
            "<p><a href=\"a.md\">see [1] here</a> and <a href=\"c\"><img src=\"b.svg\" alt=\"badge\"/></a></p>",
        ),
        // Not a definition, but a footnote, and an address that is refused.
        (
            "Text[^1] [x](javascript:a)\n\n[^1]: note",
            "<p>Text[^1] x</p><p>[^1]: note</p>",
        ),
    ]);
}

#[test]
fn an_empty_cell_keeps_its_column() {
    let head = "| Name | Old | New |\n| :-- | --: | :-: |\n";
    let table = |rows: &str| {
        format!(
            "<table><thead><tr><th align=\"left\">Name</th><th align=\"right\">Old</th>\
             <th align=\"center\">New</th></tr></thead>{rows}</table>"
        )
    };
    let row = |[name, old, new]: [&str; 3]| {
        format!(
            "<tr><td align=\"left\">{name}</td><td align=\"right\">{old}</td><td align=\"center\">{new}</td></tr>"
        )
    };
    let text = format!(
        "{head}| cpu | | 3 |\n| | 1 | 2 |\na || c\n| short |\n| 1 | 2 | 3 | 4 |\n| `a \\| b` | c \\| d | |"
    );
    let rows = [
        ["cpu", "", "3"],
        ["", "1", "2"],
        ["a", "", "c"],
        ["short", "", ""],
        ["1", "2", "3"],
        ["<code>a | b</code>", "c | d", ""],
    ];
    assert_renders(&[(&text, &table(&rows.map(row).concat()))]);
}

#[test]
fn code_shows_as_it_is_written() {
    assert_renders(&[
        (
            "1. Run\n\n   ```sh\n   docker run \\\n     image\n\n   next\n   ```",
            "<ol><li><p>Run</p><pre><code>docker run \\\n  image\n\nnext</code></pre></li></ol>",
        ),
        (
            "> ```\n> a\n>  b\n> ```",
            "<blockquote><pre><code>a\n b</code></pre></blockquote>",
        ),
        ("    a\n\n      b\n", "<pre><code>a\n\n  b</code></pre>"),
        ("  ```\n  a\n    b\n  ```", "<pre><code>a\n  b</code></pre>"),
        ("  ```\n\n  a\n  ```", "<pre><code>\na</code></pre>"),
        (
            "- ```\n\n    a\n  ```",
            "<ul><li><pre><code>\n  a</code></pre></li></ul>",
        ),
        (
            "> `a\n> b` and `` ` ``",
            "<blockquote><p><code>a b</code> and <code>`</code></p></blockquote>",
        ),
    ]);
}

#[test]
fn windows_line_ends_change_nothing() {
    let text = "<p align=\"center\">\nlogo\n</p>\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\nx  \ny\n\n\
                ```\na\nb\n```\n\n[ref]: a.md\n\n[ref]\n";
    let pages = render(&[text.to_owned(), text.replace('\n', "\r\n")]);
    assert_eq!(pages[0], pages[1]);
    for part in ["<table", "<br/>", "<pre", "href=\"a.md\""] {
        assert!(pages[1].contains(part), "{part}: {}", pages[1]);
    }
}

#[test]
fn other_markup_follows_commonmark_and_github() {
    assert_renders(&[
        // Only an empty line makes the paragraphs of a list.
        (
            "- a\n  - b\n- [x] c",
            "<ul><li>a<ul><li>b</li></ul></li><li><input type=\"checkbox\" disabled=\"\" readOnly=\"\" checked=\"\"/>c</li></ul>",
        ),
        ("- a\n\n- b", "<ul><li><p>a</p></li><li><p>b</p></li></ul>"),
        (
            "~one~ ~~two~~ ~~~three~~~ ~5 and ~6",
            "<p><del>one</del> <del>two</del> ~~~three~~~ ~5 and ~6</p>",
        ),
        ("&nbsp;a &rarr; &#8594; &eacute;", "<p>\u{a0}a → → é</p>"),
        ("<!-- a --> kept\n\n<!-- gone -->", "<p> kept</p>"),
        (
            "[www.a.example](b)",
            "<p><a href=\"b\">www.a.example</a></p>",
        ),
    ]);
}

/// Names that every JavaScript object has are no entities.
#[test]
fn an_unknown_entity_shows_as_it_is() {
    let names = ["__proto__", "constructor", "toString", "nope"];
    let texts = names.map(|name| format!("&{name}; &copy;"));
    for (name, html) in names.iter().zip(render(&texts)) {
        assert!(html.contains(&format!("&amp;{name}; ©")), "{html}");
    }
}

#[test]
fn a_text_that_takes_too_long_shows_as_it_is() {
    let (names, texts): (Vec<_>, Vec<_>) = hostile(300_000).into_iter().unzip();
    let pages = render(&texts);
    for ((name, text), html) in names.iter().zip(&texts).zip(&pages) {
        assert!(is_plain(html, text), "{name}");
    }
}

#[test]
fn an_odd_text_shows_with_its_formatting_while_it_is_short() {
    let (names, texts): (Vec<_>, Vec<_>) = hostile(400)
        .into_iter()
        // Their nesting has a limit whatever their length is.
        .filter(|(name, _)| {
            !matches!(
                *name,
                "ordered lists" | "bullet lists" | "quotes" | "a long run"
            )
        })
        .unzip();
    let pages = render(&texts);
    for (name, html) in names.iter().zip(&pages) {
        assert!(!html.contains(REASON), "{name}");
    }
}

#[test]
fn a_long_document_shows_in_full() {
    let mut text = long_document(1_000_000);
    text += "# The end\n\n*last* words\n";
    // No budget ends the search for a line break after each of these spaces.
    text += &format!("\na{}b\n", " ".repeat(1_000_000));
    let html = &render(std::slice::from_ref(&text))[0];
    assert!(!html.contains(REASON));
    let sections = text.matches("## Section").count();
    assert_eq!(html.matches("<h2").count(), sections);
    assert_eq!(html.matches("<table").count(), sections);
    assert!(html.contains("The end</h1>"));
    assert!(html.contains("<em>last</em> words"));
}

/// So many small blocks parse in no time, but React takes seconds for them.
#[test]
fn a_text_of_too_many_blocks_shows_as_it_is() {
    let texts = [
        fill("a\n\n", 1_000_000),
        fill("`a` ", 1_000_000),
    ];
    for (html, text) in render(&texts).iter().zip(&texts) {
        assert!(is_plain(html, text));
    }
}

/// A page has a limited multiple of its text, whatever the text makes it repeat.
#[test]
fn a_short_text_makes_no_long_page() {
    let half = 32_000;
    let long = "b".repeat(half);
    let uses = |label: &str| fill(&format!("{label}\n\n"), half);
    let mut texts: Vec<String> = [
        format!("[a]: http://x/{long}\n\n{}", fill("[a][a][a]\n\n", half)),
        format!("[a]: http://x/{long}\n\n{}", uses("![a]")),
        format!("[a]: x \"{long}\"\n\n{}", uses("[a]")),
        format!("[a]: {long}\n\n{}", uses("[b][a]")),
        // A refused address shows nothing, but takes time to read.
        format!("[a]: foo:{long}\n\n{}", uses("[a]")),
    ]
    .into();
    // Each row shows a cell for each of the columns.
    let wide = |columns, rows| {
        let line = |cell: &str| cell.repeat(columns);
        format!("{}\n{}\n{}", line("|a"), line("|-"), "|\n".repeat(rows))
    };
    texts.push(wide(1_500, 1_500));
    let pages = render(&texts);
    for (text, html) in texts.iter().zip(&pages) {
        assert!(!html.contains(REASON));
        let ratio = html.len() / text.len();
        assert!(ratio < 100, "{ratio}: {}", &text[..40]);
    }
    // What has no room shows its source.
    assert!(pages[0].contains(">a</span></a>") && pages[0].contains("[a][a][a]</p>"));
    // Usual texts have room for all.
    let texts = [
        format!("{}\n\n[a]: https://a.example/{}", fill("[a] ", 4_000), "b".repeat(80)),
        wide(20, 100),
    ];
    let pages = render(&texts);
    assert_eq!(pages[0].matches("<a ").count(), 1_000);
    assert_eq!(pages[1].matches("<td").count(), 2_000);
}

/// The budget of the parser doesn't cover what rendering does.
#[test]
fn rendering_takes_no_longer_for_odd_code() {
    let texts = [
        format!("` {}`", "a".repeat(1_000_000)),
        format!("` {}`", " a".repeat(500_000)),
        "` a ` ` a` `a ` `  `".to_owned(),
    ];
    let pages = render(&texts);
    assert!(pages[0].contains("> aaa"));
    assert_eq!(
        render_bare(&[&texts[2]]),
        ["<p><code>a</code> <code> a</code> <code>a </code> <code>  </code></p>"]
    );
}

#[test]
fn nesting_has_a_limit() {
    let quotes = |depth: usize| format!("{}deep", "> ".repeat(depth));
    let emphasis = |depth: usize| format!("{}deep{}", "*a _a ".repeat(depth), "_*".repeat(depth));
    let texts = [quotes(90), quotes(110), emphasis(45), emphasis(60)];
    let pages = render(&texts);
    assert_eq!(pages[0].matches("<blockquote").count(), 90);
    assert!(is_plain(&pages[1], &texts[1]));
    assert_eq!(pages[2].matches("<em>").count(), 90);
    assert!(is_plain(&pages[3], &texts[3]));
}

/// The server renders in JavaScriptCore, and Chromium and Node run V8. A text that only one of them
/// refused would show in two ways: on the page, and in the preview of the editor.
#[test]
fn the_browser_and_the_server_show_the_same() {
    let directory = tempfile::tempdir().unwrap();
    let bundle = directory.path().join("render.mjs");
    let build = r#"
        const [program, outfile] = JSON.parse(await Bun.stdin.text());
        const result = await Bun.build({
          entrypoints: ["./render.ts"],
          target: "node",
          plugins: [{
            name: "program",
            setup(build) {
              build.onResolve({ filter: /^\.\/render\.ts$/ }, () => ({ path: process.cwd() + "/render.ts" }));
              build.onLoad({ filter: /\/render\.ts$/ }, () => ({ contents: program, loader: "ts" }));
            },
          }],
        });
        await Bun.write(outfile, result.outputs[0]);
        console.log("null");
    "#;
    run_bun(build, &json!([RENDER, bundle]));

    let mut texts = vec![long_document(20_000)];
    // The sizes go from texts that show with their formatting to some that don't.
    for size in [300, 3_000, 10_000, 30_000, 100_000] {
        texts.extend(hostile(size).into_iter().map(|(_, text)| text));
    }
    let server = render(&texts);
    let input = serde_json::to_vec(&texts).unwrap();
    let browser = run("node", &[bundle.to_str().unwrap()], &input);
    let browser: Vec<String> = serde_json::from_slice(&browser).unwrap();
    let plain = server.iter().filter(|html| html.contains(REASON)).count();
    assert!((texts.len() / 4..texts.len()).contains(&plain), "{plain}");
    for ((server, browser), text) in server.iter().zip(&browser).zip(&texts) {
        assert!(
            server == browser,
            "{}…",
            text.chars().take(80).collect::<String>()
        );
    }
}

/// The editor highlights with a parser of its own. It must not freeze either, and what is around the
/// costly text keeps its markup.
#[test]
fn the_editor_parses_only_what_it_can_in_time() {
    let mut texts: Vec<String> = hostile(300_000).into_iter().map(|(_, text)| text).collect();
    texts.push(fill("a <?", 1_000_000));
    let result = run_bun(
        r#"
        const { GFM, parser } = await import("@lezer/markdown");
        const { editorLimits } = await import("./src/lib/markdown.ts");
        const [document, texts] = await Bun.stdin.json();
        const plain = parser.configure(GFM);
        const limited = parser.configure([editorLimits, GFM]);
        const around = (text) => {
          const all = "*first*\n\n" + text + "\n\n# *last*\n";
          const marked = [];
          limited.parse(all).iterate({
            enter: ({ name, from }) => {
              if (name === "Emphasis" && (from === 0 || from === all.length - 7)) marked.push(all.slice(from, from + 6));
            },
          });
          return marked;
        };
        console.log(JSON.stringify([
          plain.parse(document).toString() === limited.parse(document).toString(),
          texts.map(around).filter((marks) => marks.join() !== "*first,*last*").length,
        ]));
        "#,
        &json!([long_document(100_000), texts]),
    );
    assert_eq!(result, json!([true, 0]));
}

/// A page looks at its document before it renders it: for its links, and for its title.
#[test]
fn a_text_that_shows_as_it_is_has_no_links_and_no_title() {
    let page = run_bun(
        r##"
        const { hasTitle, relativeTargets } = await import("./src/components/markdown.tsx");
        const { readMarkdown } = await import("./src/lib/markdown.ts");
        const about = (text) => {
          const document = readMarkdown(text);
          return [relativeTargets(document), hasTitle(document)];
        };
        const text = "# Title\n\n[page](a.md), ![image](b.png), [site](https://x.example), [again](a.md)\n\n";
        console.log(JSON.stringify([about(text), about(text + "[a](".repeat(100_000))]));
        "##,
        &Value::Null,
    );
    assert_eq!(page, json!([[["a.md", "b.png"], true], [[], false]]));
}

/// A table ends at a line `---`, which is a rule. It was a heading with the source of the table.
/// The parts of a page that patterns look for take no longer in text made for them.
#[test]
fn addresses_and_conflict_labels_are_read_in_no_time() {
    let result = run_bun(
        r##"
        // Vite provides the routes.
        Bun.plugin({ name: "routes", setup: (build) => build.module("$routes", () => ({ exports: { href: () => "" }, loader: "object" })) });
        const { resolveRepoPath } = await import("./src/lib/project-route.ts");
        const { parseJjConflictMarkers } = await import("./src/components/ui/conflict-view.tsx");
        const start = performance.now();
        const paths = ["?".repeat(1_000_000) + "\u2028x", "../b.md?x#y", "b.md#x\n?", "#x"].map((target) => resolveRepoPath("docs/a.md", target));
        const labels = ["main to it to side #1", "a to ".repeat(200_000) + "\u2028x"].map((label) => {
          const text = `<<<<<<< Conflict 1 of 1\n%%%%%%% diff from ${label}\n-a\n+b\n+++++++ side #2\nc\n>>>>>>> Conflict 1 of 1 ends\n`;
          const conflict = parseJjConflictMarkers(text).find((region) => region.kind === "conflict");
          return [conflict.bases[0].label.slice(0, 10), conflict.sides[0].label];
        });
        console.log(JSON.stringify([paths, labels, performance.now() - start < 5_000]));
        "##,
        &Value::Null,
    );
    let expected = json!([
        ["docs", "b.md", "docs/b.md", "docs"],
        [["main to it", "side #1"], ["a to a to ", "\u{2028}x"]],
        true
    ]);
    assert_eq!(result, expected);
}

/// Link definitions show nothing, so they don't count as parts of the page. Footnotes do.
#[test]
fn a_long_changelog_shows_with_its_formatting() {
    let entries = |label: &str| -> String {
        (0..15_000)
            .map(|at| format!("- [{label}{at}]\n\n[{label}{at}]: https://a.example/{at}\n\n"))
            .collect()
    };
    let pages = render(&[entries("v"), entries("^") + &entries("^")]);
    assert_eq!(pages[0].matches("<a ").count(), 15_000);
    assert!(pages[1].contains(REASON));
}

#[test]
fn a_rule_can_follow_a_table() {
    let html = &render(&["| a |\n| - |\n| b |\n---\nafter\n".to_owned()])[0];
    let (table, rest) = html.split_once("</table>").unwrap();
    assert!(table.contains("<td>b</td>"), "{html}");
    assert!(rest.contains("<hr"), "{html}");
    assert!(!html.contains("<h2"), "{html}");
}

/// The server never shows the changes of a side of a conflict, so it must not look for them.
#[test]
fn a_conflict_renders_on_the_server_without_comparing_its_sides() {
    let html = run_bun(
        r#"
        const { createElement } = await import("react");
        const { renderToString } = await import("react-dom/server");
        const { ConflictView } = await import("./src/components/ui/conflict-view.tsx");
        // Myers' algorithm takes steps with the square of the number of changed lines: minutes for these.
        const lines = (name, count) => Array.from({ length: count }, (_, index) => `${name} ${index}`);
        const term = (name, count) => ({ label: name, lines: lines(name, count) });
        const file = (count) => ({
          path: "file.txt",
          regions: [{ kind: "conflict", sides: [term("one", 2), term("two", count)], bases: [term("base", count)] }],
        });
        const same = file(2);
        same.regions[0].sides[1].lines = same.regions[0].bases[0].lines;
        console.log(JSON.stringify([
          renderToString(createElement(ConflictView, { file: file(20_000) })).includes("two 19999"),
          renderToString(createElement(ConflictView, { file: same })).includes("No changes from its base."),
        ]));
        "#,
        &Value::Null,
    );
    assert_eq!(html, json!([true, true]));
}

#[test]
fn the_inputs_of_a_flake_are_each_read_a_few_times() {
    let result = run_bun(
        r#"
        const { flakeInputs } = await import("./src/lib/flake.ts");
        let reads = 0;
        const named = (name, rest) => ({ get name() { reads++; return name; }, ...rest });
        const count = 2_000;
        const range = Array.from({ length: count }, (_, index) => index);
        const lock = {
          root: "root",
          nodes: [
            { key: "root", inputs: [named("both", { node: "n", target: "n" }), ...range.map((index) => named(`locked${index}`, { follows: ["both"], target: "n" }))] },
            { key: "n", inputs: [] },
          ],
        };
        const declared = [...range.map((index) => named(`declared${index}`)), named("both", { url: 1 }), named("both", { url: 2 })];
        const inputs = flakeInputs(declared, lock);
        const few = reads < 20 * count;
        const both = inputs.filter((input) => input.name === "both");
        const last = inputs.at(-1);
        console.log(JSON.stringify([
          few,
          inputs.length,
          both.map((input) => [input.declared.url, input.node?.key]),
          [last.name, last.declared ?? null, last.node ?? null, last.followed.key],
        ]));
        "#,
        &Value::Null,
    );
    assert_eq!(
        result,
        json!([
            true,
            4_002,
            [[1, "n"], [1, "n"]],
            ["locked1999", null, null, "n"]
        ])
    );
}
