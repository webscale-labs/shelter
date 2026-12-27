# Code page

The Code section replaced the Files and Commits sections. Design: Figma page `306:7310`, section `306:10960`, frames `445:3604` (directory + rail), `445:3803` (file, Symbols), `454:3378` (file, History). The frames still say "Files" and show a `Browse files at <rev>` button where the page has its change row; the page is what this document describes, not the frames' labels.

## URLs

| URL | Page |
| --- | --- |
| `/{owner}/{project}/code[?revset=&offset=]` | the root directory of `trunk()` |
| `/{owner}/{project}/code/{rev}[/{path…}][?revset=&offset=&tab=history]` | a directory or a file of `rev` |
| `/{owner}/{project}/changes/{rev…}` | one change and its diff; `rev` may span segments (`feature/x`) |

Nav: one item, **Code** (section id `code`); it is also active on `/changes/…`, whose section is `changes`. The palette's "Go to" follows the nav.

Route helpers (`src/lib/project-route.ts`): `codeHref(path, rev, file?, search?)`, `changeHref(path, commitId)` (pinned with `commit_id(…)`), `withSearch(url, search)`.

The old `/files…` and `/commits…` URLs are gone: they answer with the project's 404.

## Layout and contract (`src/components/project-code.tsx`)

The breadcrumb (project name, then the path) is the whole location bar; it never shows or picks a revision. Below it, on a file page, the file tree (260px, from `xl` only); then a main column and a 300px column beside it (stacked below `lg`). From those breakpoints the sidebars are sticky (`top-3`, the gap between the change row and the file, which the file header's cover fills) and scroll inside their cards; each is shorter than the window by that 12px and the shell's bottom padding (`100dvh - 2.75rem`, `- 3.25rem` from `xl`), so the end of a short page never pushes it up.

- **File tree** (file pages only; `FileTree` on the server, `CodeFileTree` in `code-file-tree.tsx` on the client): the root directory, with the directories above the file open. Each directory opens and closes in place (a `<button>`, `aria-expanded`); the first time, its entries are read with `browse_files` at the page's commit. Opened and closed directories stay so across files of the same commit; a newly shown file opens the directories above it; the tree is keyed by the commit, so another revision starts fresh. Files, symlinks, and submodules are plain `<a>` to `/code/{rev}/{path}` with the rail's query, so they open in a new tab; the page's file is tinted (`aria-current="page"`). A plain click navigates with `scroll: false` instead of the runtime's jump to the top: the sidebars and the tree's own scroll stay, and a page scrolled into the old file moves only so far that the new file (the last child of `data-slot="code-main"`) starts under the sticky header. The card always fills the window's height (`h-`, not `max-h-`) and scrolls in a `ScrollArea`, whose overlay bar shows only while hovered or scrolling. Icons: the server reads the open directories, names each entry's icons (`entryIcons`), and renders each icon once; a directory read later loads `file-icon.tsx` (with its table, about 97 KB gzipped) as its own chunk, once.
- **Main column**: the change row (`CommitLine`: author, change ID, commit ID, description, age) of the revision the page reads, ending with `View change →` to `/changes/{rev}`, the one way from the tree to the diff. Then the directory's entries (`Entries`) or the file (`FileContent`, or `ConflictView` for a conflict of lines).
- **Beside a directory: the Changes rail.** Header `Changes` and `LogPage.count` (no number when the count is `null`). The line field, the selected change when it is off the line, a page of `project_log(line, offset, 20)`, a pager (`← Newer`, `Older →`), and `Browse files at {change}`.
- **Beside a file: the sidebar**, one card with segmented tabs `Symbols | History`. Symbols is first and the default (`?tab=history` opens History; a newly opened file starts on the tab its URL names). Symbols: `file_symbols` of the page's commit, grouped Modules, Types, Implementations, Functions, Constants, each in file order; a symbol links to `#L{line}`, which `FileView` selects and scrolls to. History: the same field, off-line row, rows, and pager as the rail over `file_log(line, path, offset, 20)`: the changes of the line that touch the file. The card's one footer action is `Browse files at {change}`.

**Entry icons**: Catppuccin's file and folder icons (folders by name, open in the tree when expanded), picked by `entryIcons` in `file-icon.tsx`; see [file-icons.md](file-icons.md).

**Long names** never widen the page: `FileName` (`src/components/file-name.tsx`) shortens the names of the listing, the breadcrumb, the file tree, and the file header in the middle, with the whole name as tooltip. In the file header the folders give way before the name, and the tree stops indenting after 10 levels.

**File header** (`FileContent`): sticky at `top-3` like the sidebars, so the three tops line up. The file's folders (each a link to its directory, with the rail's query), its name, size, then a copy button (text files only; `CopyRawButton` fetches the raw URL on click, so a truncated file copies whole and the text isn't sent twice) and `Raw`, which opens in a new tab. The header draws its own border over the card's (`-mx-px -mt-px`), so the card must not clip (`overflow-*` would cut that border and show a second, inset top edge, and `overflow-hidden` would also stop the sticking); only the body below it clips to round its corners.

The rail lists one **line**: the history of a revision, newest first. By default it is `::trunk()`, so its top row is the default bookmark's change, the one `/code` reads. The rail is the only revision control:

- A row's description selects its revision: `/code/commit_id(<id>)/{same path}` with the rail's query kept, so the line and its page stay. The selected row is tinted (`bg-accent-subtle`, its change ID in `text-accent`); each row also has `View change →`.
- The line field (`RevsetField`, `src/components/revset-field.tsx`) is a combobox over `?revset=`: it shows the line, never the selected change. It suggests the project's bookmarks (the default one first) and tags; picking one lists its history (`::fix-x`; the default bookmark is `::trunk()`) and submits. Any revset typed into it is listed as it is when Enter submits it. `?revset=::trunk()` is the default and stays out of the links. A range (`a..b`) also offers `Compare a → b`.
- When the selected change is not on the line (a link from a proposal, a side bookmark), the rail pins it above the list, tinted, with "Not on {line} · Show its history", which switches the line to `::{change}`. The check is one `project_log` of `commit_id(…) & (line)`.
- `Browse files at {change}` opens the root directory at the selected change, pinned by commit ID, keeping the rail's query.
- Links into other paths (entries, breadcrumb) keep `revset` and `offset` and drop `tab`.

The Compare page's From and To fields are the same `RevsetField`, without `line`: a picked ref is written as it is, and nothing submits until Compare.

## Code intelligence

A project with a [SCIP](https://github.com/sourcegraph/scip) index has go to definition, references, and documentation in its files (`src/components/code-scip.tsx`, over `FileView`), and the `#symbol` search of the palette. Without one, and for visitors, who get no index and make no call for one, the page is as above.

**The index.** A trunk job makes it after its checks passed; a failure is a line in the job's log and in Settings, and never fails the job. `scip_index::plan_builds` picks the flake's outputs `scip.<system>.<name>`, derivations whose output is an `index.scip` or a directory with one. A flake without any, on any system, gets the indexers that its `devShells.<system>.default` has, run offline on a copy of the checkout: `rust-analyzer` with a `Cargo.toml` at the root, `scip-typescript` with a `package.json`. What they need, such as vendored crates, must be in the shell. `scip_index::ingest` merges those of a job into the files that `src/server/scip_store.rs` describes, under `scip-indices/<project>/` in the data directory. It reads one document at a time and a lookup reads one small file, so neither depends on the size of the index. Each system that builds a commit has its own index, and lookups use them together. A project keeps the 64 newest indexed commits, in at most 2 GiB. The directory goes with the project (`project_data.rs`).

**Which index a commit uses**: its own, else that of its nearest indexed ancestor, which the page says. Positions are then those of the open commit: they move with the lines, and a line that changed since has none. A definition whose line changed links to the indexed commit instead.

**Definitions in other projects.** A symbol that the project does not define is looked up in the Shelter projects that the commit's lock files pin, at the pinned commits, whatever the version in its name. An override in Settings names one project instead. If none of them is pinned, the project that owns the package name (the first one whose index defines it) answers with its trunk, marked as not pinned. The RPCs, REST, and MCP all take the reader: projects that they can't read, and commits whose CI output they may not see, give nothing.

**In the page.** Pierre's token events give the line and the column, since the code is in a shadow root. A click opens a panel with the documentation and the definitions, over a bar that sticks to the bottom of the window, so nothing above moves; resting the pointer on a symbol shows its documentation; F12 opens the definition and Shift+F12 lists the references. A `local` symbol means something in its file only, so lookups take the file.

## States

Each renders in place, the rest of the page still there:

| Case | Shows |
| --- | --- |
| Revision or path not found, bad `rev` | `Problem` with the read's message in the main column; the rail beside it (no selected row, no `Browse files at`), so another revision can be picked for the same path |
| Revset parse error, timeout | `Problem` inside the rail or History; the field keeps the text |
| Empty revset or page | "The revset X has no changes" / "No change of X touches {path}" |
| No outline | a note by `FileSymbols.unavailable` (unsupported language, binary, too large, conflicted, link or submodule, too much for the parser); a failed `file_symbols` read says so |
| Empty directory | `Entries`' empty state |
| A render that fails anyway | `src/routes/root-error.tsx`: the status, the message, and the error digest of the server's log record |

Server components pass a failed read on as its message (`Problem`, `errorMessage`, `settle`, and `Failed` in `src/components/problem.tsx`), never as the error: in a development build React serializes a server component's props, and a Treat call's error among them broke the Flight stream (`chunk.reason.enqueueModel is not a function`) on a page whose read failed. `settle` keeps only the failures of calls (`callFailure`) and throws anything else again, such as the end of the render when the browser left before the page was complete, so that a page doesn't go on asking for reads. The Code, change, Compare, Releases, Overview (flake summary), and proposal review pages follow it.

## Not here

No Download card, no per-revision archive or `Source` control; the header's `Downloads` button goes to Releases. Entries show no last change per path (the frames do): nothing reads it yet.

Backend: [project-reads.md](project-reads.md), section "File logs, log counts, and symbols".
