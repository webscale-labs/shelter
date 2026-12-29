//! The files of a hosted site: an index of its NAR, and the answer that it has for each request path.
//! A site is served from byte ranges of the NAR, so no path of a file system is ever made here.

use std::io::{BufReader, Read};

use anyhow::{Context as _, bail, ensure};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};

use crate::server::nar::{NarEvent, NarNode, NarReader};

const MIB: u64 = 1 << 20;

/// The bytes of a site's NAR: 256 MiB, like a rebuild's.
pub const MAX_SITE_BYTES: u64 = 256 * MIB;

/// The files, folders and links of a site.
pub const MAX_SITE_ENTRIES: usize = 20_000;

/// The bytes of a path in a site.
const MAX_SITE_PATH: usize = 1024;

/// How many links may lie between a link and its file, itself included.
const MAX_LINK_HOPS: usize = 40;

/// What a name in a `Location` is written with; the rest is percent-encoded.
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The answer of a site to a request path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    File(File),
    /// To this path, percent-encoded, of a folder.
    Redirect(String),
    /// With the site's own page for that, if it has one.
    NotFound(Option<File>),
}

/// A file of a site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    /// Where its bytes start in the NAR.
    pub offset: u64,
    pub size: u64,
    /// Hex.
    pub sha256: String,
    /// The last part of its path, which tells its type.
    pub name: String,
}

/// The files, folders and links of a site.
#[derive(Debug, Serialize, Deserialize)]
pub struct Index {
    /// The entries of each folder are together, sorted by name. The last one is the site itself.
    entries: Box<[Entry]>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    name: Box<str>,
    node: Node,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Node {
    File {
        offset: u64,
        size: u64,
        sha256: [u8; 32],
    },
    Folder {
        /// The position of its first entry.
        first: usize,
        len: usize,
    },
    /// The position of the file or folder that it leads to, past all other links. Until
    /// [`Index::resolve_links`], its number.
    Link(usize),
}

/// A folder whose entries [`Index::read`] still reads.
struct OpenFolder {
    name: Box<str>,
    /// The length of its path with a `/` at the end, or 0 for the site itself.
    path_len: usize,
    entries: Vec<Entry>,
}

/// A link that [`Index::resolve_links`] follows.
struct Walk<'a> {
    /// Its number.
    link: usize,
    /// The position it got to, and the rest of the target from there.
    at: usize,
    rest: &'a [u8],
    hops: usize,
}

impl Index {
    /// Reads the site in `nar`, which has `size` bytes and is the output `store_path` of the package
    /// `package`. The error says to people why it is no site.
    pub fn read(
        nar: impl Read,
        size: u64,
        store_path: &str,
        package: &str,
    ) -> anyhow::Result<Self> {
        ensure!(size <= MAX_SITE_BYTES, too_large(size));
        let mut reader = NarReader::new(BufReader::new(nar.take(size)));
        let Some(NarEvent::Entry {
            node: NarNode::Folder,
            ..
        }) = reader.read_event()?
        else {
            bail!("The package `{package}` is a file, not a folder.");
        };
        let mut entries = Vec::new();
        let mut targets = Vec::new();
        let mut open = vec![OpenFolder {
            name: "".into(),
            path_len: 0,
            entries: Vec::new(),
        }];
        let mut count = 0;
        while let Some(event) = reader.read_event()? {
            count += usize::from(matches!(event, NarEvent::Entry { .. }));
            if count > MAX_SITE_ENTRIES {
                // Only the number still matters.
                continue;
            }
            let NarEvent::Entry { name, node } = event else {
                let folder = open.pop().context("a NAR has an end too many")?;
                let node = Node::Folder {
                    first: entries.len(),
                    len: folder.entries.len(),
                };
                entries.extend(folder.entries);
                let entry = Entry {
                    name: folder.name,
                    node,
                };
                match open.last_mut() {
                    Some(parent) => parent.entries.push(entry),
                    None => entries.push(entry),
                }
                continue;
            };
            let name = String::from_utf8(name).map_err(|err| {
                let name = String::from_utf8_lossy(err.as_bytes());
                anyhow::anyhow!("The name `{name}` is not UTF-8.")
            })?;
            let parent = open.last_mut().context("a NAR has more after its end")?;
            let path_len = parent.path_len + name.len();
            ensure!(
                path_len <= MAX_SITE_PATH,
                "The path of `{name}` has {} bytes. The limit is {}.",
                grouped(path_len),
                grouped(MAX_SITE_PATH)
            );
            let name = name.into_boxed_str();
            let node = match node {
                NarNode::File {
                    offset,
                    size,
                    sha256,
                    ..
                } => Node::File {
                    offset,
                    size,
                    sha256,
                },
                NarNode::Link(target) => {
                    targets.push(target);
                    Node::Link(targets.len() - 1)
                }
                NarNode::Folder => {
                    open.push(OpenFolder {
                        name,
                        path_len: path_len + 1,
                        entries: Vec::new(),
                    });
                    continue;
                }
            };
            parent.entries.push(Entry { name, node });
        }
        ensure!(
            count <= MAX_SITE_ENTRIES,
            "The site has {} files and folders. The limit is {}.",
            grouped(count),
            grouped(MAX_SITE_ENTRIES)
        );
        let mut index = Self {
            entries: entries.into_boxed_slice(),
        };
        index.resolve_links(&targets, store_path)?;
        Ok(index)
    }

    /// Points each link, whose target is `targets` at its number, to its file or folder. Each target is
    /// walked once, however many links lead through it.
    fn resolve_links(&mut self, targets: &[Vec<u8>], store_path: &str) -> anyhow::Result<()> {
        let mut parents = vec![self.root(); self.entries.len()];
        let mut links = vec![0; targets.len()];
        for (at, entry) in self.entries.iter().enumerate() {
            match entry.node {
                Node::Folder { first, len } => parents[first..first + len].fill(at),
                Node::Link(link) => links[link] = at,
                Node::File { .. } => {}
            }
        }
        let path = |link: usize| {
            let mut at = links[link];
            let mut names = Vec::new();
            while at != self.root() {
                names.push(&*self.entries[at].name);
                at = parents[at];
            }
            names.reverse();
            names.join("/")
        };
        let outside = |link| {
            anyhow::anyhow!(
                "`{}` links to another store path. Copy the file into the output, for example with \
                 `cp -L`.",
                path(link)
            )
        };
        let walk = |link: usize| {
            let target = &*targets[link];
            let (at, rest) = if target.starts_with(b"/") {
                let rest = target
                    .strip_prefix(store_path.as_bytes())
                    .filter(|rest| rest.is_empty() || rest.starts_with(b"/"));
                (self.root(), rest.ok_or_else(|| outside(link))?)
            } else {
                (parents[links[link]], target)
            };
            anyhow::Ok(Walk {
                link,
                at,
                rest,
                hops: 1,
            })
        };
        let too_long = |link| {
            anyhow::anyhow!(
                "`{}` leads through more than {MAX_LINK_HOPS} links.",
                path(link)
            )
        };
        // Where each link ends, and after how many hops.
        let mut ends: Vec<Option<(usize, usize)>> = vec![None; targets.len()];
        for link in 0..targets.len() {
            if ends[link].is_some() {
                continue;
            }
            // Each one waits for the one after it.
            let mut open = vec![walk(link)?];
            while let Some(top) = open.last_mut() {
                if let Node::Link(next) = self.entries[top.at].node {
                    if let Some((end, hops)) = ends[next] {
                        top.at = end;
                        top.hops += hops;
                    } else {
                        // A loop gets here, too.
                        ensure!(open.len() < MAX_LINK_HOPS, too_long(link));
                        open.push(walk(next)?);
                    }
                    continue;
                }
                if top.rest.is_empty() {
                    ensure!(top.hops <= MAX_LINK_HOPS, too_long(top.link));
                    ends[top.link] = Some((top.at, top.hops));
                    open.pop();
                    continue;
                }
                let missing =
                    || format!("`{}` links to a file that doesn't exist.", path(top.link));
                // Also before a `/`, `.` or `..`, only a folder may be.
                let is_folder = matches!(self.entries[top.at].node, Node::Folder { .. });
                ensure!(is_folder, missing());
                let end = top.rest.iter().position(|byte| *byte == b'/');
                // A `/` is a step by itself, so that one at the end counts.
                let (part, rest) = top.rest.split_at(end.unwrap_or(top.rest.len()).max(1));
                top.rest = rest;
                match part {
                    b"/" | b"." => {}
                    b".." if top.at == self.root() => return Err(outside(top.link)),
                    b".." => top.at = parents[top.at],
                    name => {
                        top.at = self.entry(top.at, name).with_context(missing)?;
                    }
                }
            }
        }
        for entry in &mut self.entries {
            if let Node::Link(link) = &mut entry.node
                && let Some((end, _)) = ends[*link]
            {
                *link = end;
            }
        }
        Ok(())
    }

    /// The answer to the path of a request, as it was sent, without its query. With `spa`, a path that
    /// the site doesn't have gives its `/index.html`, unless the last part has a dot.
    pub fn lookup(&self, path: &str, spa: bool) -> Answer {
        let not_found = || Answer::NotFound(self.file(self.root(), "404.html"));
        // Split first, so an encoded `/` is a part of a name, which no file has.
        let decoded = path.strip_prefix('/').and_then(|path| {
            path.split('/')
                .map(|part| percent_decode_str(part).decode_utf8().ok())
                .collect::<Option<Vec<_>>>()
        });
        let Some(parts) = decoded else {
            return not_found();
        };
        let Some((last, folders)) = parts.split_last() else {
            return not_found();
        };
        let folder = folders.iter().try_fold(self.root(), |folder, name| {
            self.entry(self.target(folder), name.as_bytes())
        });
        let found = folder.and_then(|folder| {
            let folder = self.target(folder);
            if last.is_empty() {
                return self.file(folder, "index.html").map(Answer::File);
            }
            let entry = self.entry(folder, last.as_bytes())?;
            if let Node::Folder { .. } = self.entries[self.target(entry)].node {
                // Each part is a name of the index here, so none is empty.
                let mut location = String::from("/");
                for name in &parts {
                    location.extend(utf8_percent_encode(name, ENCODED));
                    location.push('/');
                }
                return Some(Answer::Redirect(location));
            }
            self.file(folder, last).map(Answer::File)
        });
        found.unwrap_or_else(|| {
            let page = self
                .file(self.root(), "index.html")
                .filter(|_| spa && !last.contains('.'));
            page.map_or_else(not_found, Answer::File)
        })
    }

    /// The bytes of memory that it takes, at most.
    pub fn memory(&self) -> usize {
        // What an allocation takes besides its bytes, or instead of a few.
        const ALLOCATION: usize = 32;
        let names = self.entries.iter().map(|entry| entry.name.len());
        size_of_val(&*self.entries) + names.map(|len| len + ALLOCATION).sum::<usize>()
    }

    fn root(&self) -> usize {
        self.entries.len() - 1
    }

    /// The position of the entry `name` of the folder at `folder`.
    fn entry(&self, folder: usize, name: &[u8]) -> Option<usize> {
        let Node::Folder { first, len } = self.entries[folder].node else {
            return None;
        };
        let entries = &self.entries[first..first + len];
        let found = entries.binary_search_by(|entry| entry.name.as_bytes().cmp(name));
        found.ok().map(|at| first + at)
    }

    /// The position of what a link leads to, or `at` if there is none.
    fn target(&self, at: usize) -> usize {
        match self.entries[at].node {
            Node::Link(target) => target,
            _ => at,
        }
    }

    /// The file `name` of the folder at `folder`, also through a link.
    fn file(&self, folder: usize, name: &str) -> Option<File> {
        let at = self.entry(folder, name.as_bytes())?;
        let Node::File {
            offset,
            size,
            sha256,
        } = self.entries[self.target(at)].node
        else {
            return None;
        };
        Some(File {
            offset,
            size,
            sha256: hex::encode(sha256),
            name: name.to_owned(),
        })
    }
}

/// Why a NAR of `size` bytes, which are too many, is no site.
pub fn too_large(size: u64) -> String {
    format!(
        "The site has {} MiB. The limit is {} MiB.",
        size.div_ceil(MIB),
        MAX_SITE_BYTES / MIB
    )
}

/// `number` with a comma after each thousand.
fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (at, digit) in digits.char_indices() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::nar::testing::{directory, file, link, nar};

    const STORE_PATH: &str = "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-site";

    type Files<'a> = &'a [(&'a str, Vec<u8>)];

    fn read(nar: &[u8]) -> anyhow::Result<Index> {
        Index::read(nar, nar.len() as u64, STORE_PATH, "site")
    }

    /// The bytes that `nar` has where `index` says that the file of the answer to `path` is.
    fn body<'a>(nar: &'a [u8], index: &Index, path: &str) -> &'a [u8] {
        let Answer::File(file) = index.lookup(path, false) else {
            panic!("{path} is no file");
        };
        let start = usize::try_from(file.offset).unwrap();
        let body = &nar[start..][..usize::try_from(file.size).unwrap()];
        let sha256 = <sha2::Sha256 as sha2::Digest>::digest(body);
        assert_eq!(file.sha256, hex::encode(sha256), "{path}");
        body
    }

    fn refusal(nar: &[u8]) -> String {
        read(nar).unwrap_err().to_string()
    }

    fn site(files: Files) -> Vec<u8> {
        nar(directory(files))
    }

    #[test]
    fn links_lead_to_files_and_folders_inside() {
        let own = |rest: &str| link(format!("{STORE_PATH}{rest}").as_bytes());
        let nar = site(&[
            ("again", link(b"docs/up/docs/./page.html")),
            (
                "docs",
                directory(&[
                    ("index.html", file(b"docs")),
                    ("page.html", file(b"page")),
                    ("up", link(b"..")),
                ]),
            ),
            ("home", own("")),
            ("latest", link(b"docs/")),
            ("own", own("/latest/page.html")),
        ]);
        let index = read(&nar).unwrap();
        for (path, expected) in [
            ("/docs/page.html", "page"),
            ("/again", "page"),
            ("/own", "page"),
            ("/latest/", "docs"),
            ("/latest/up/home/docs/", "docs"),
        ] {
            assert_eq!(body(&nar, &index, path), expected.as_bytes(), "{path}");
        }
        // The address stays the one that was asked for.
        let redirect = Answer::Redirect("/home/latest/".into());
        assert_eq!(index.lookup("/home/latest", false), redirect);
    }

    #[test]
    fn links_out_of_the_site_are_refused() {
        for target in [
            "/etc/passwd",
            "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-site-2/logo.svg",
            "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-site/../other",
            "../../logo.svg",
            "../up/../logo.svg",
        ] {
            let assets = directory(&[("logo.svg", link(target.as_bytes()))]);
            let nar = site(&[("assets", assets), ("up", link(b"."))]);
            assert_eq!(
                refusal(&nar),
                "`assets/logo.svg` links to another store path. Copy the file into the output, for \
                 example with `cp -L`.",
                "{target}"
            );
        }
        let missing = site(&[("a", link(b"b"))]);
        assert_eq!(refusal(&missing), "`a` links to a file that doesn't exist.");
        for target in ["g/x", "g/..", "g/../d", "g/.", "g/", "h/", "h/.."] {
            let nar = site(&[
                ("a", link(target.as_bytes())),
                ("d", directory::<&str>(&[])),
                ("g", file(b"")),
                ("h", link(b"g")),
            ]);
            let expected = "`a` links to a file that doesn't exist.";
            assert_eq!(refusal(&nar), expected, "{target}");
        }
    }

    #[test]
    fn at_most_40_links_lead_to_a_file() {
        // `l00` leads to `l01` and so on, and the last one to `z`. The other order starts at the end.
        let chain = |links: usize, reverse: bool| {
            let name = |at| format!("l{:02}", if reverse { links - at } else { at });
            let mut files: Vec<_> = (0..links)
                .map(|at| {
                    let next = if at + 1 == links {
                        "z".into()
                    } else {
                        name(at + 1)
                    };
                    (name(at), link(next.as_bytes()))
                })
                .collect();
            files.sort();
            files.push(("z".into(), file(b"end")));
            nar(directory(&files))
        };
        for reverse in [false, true] {
            let nar = chain(MAX_LINK_HOPS, reverse);
            let index = read(&nar).unwrap();
            let first = if reverse { "/l40" } else { "/l00" };
            assert_eq!(body(&nar, &index, first), b"end");
            let error = refusal(&chain(MAX_LINK_HOPS + 1, reverse));
            assert!(
                error.ends_with("leads through more than 40 links."),
                "{error}"
            );
        }
        for looped in [
            site(&[("a", link(b"a"))]),
            site(&[("a", link(b"b/x")), ("b", link(b"a"))]),
        ] {
            assert_eq!(refusal(&looped), "`a` leads through more than 40 links.");
        }
    }

    #[test]
    fn only_a_folder_with_utf8_names_is_a_site() {
        for root in [file(b"x"), link(b"x")] {
            let error = refusal(&nar(root));
            assert_eq!(error, "The package `site` is a file, not a folder.");
        }
        let bad = nar(directory(&[(b"caf\xe9", file(b"x"))]));
        assert_eq!(refusal(&bad), "The name `caf\u{fffd}` is not UTF-8.");
    }

    #[test]
    fn a_site_has_limits() {
        let small = site(&[("index.html", file(b"x"))]);
        // The NAR ends before that size, so only a larger one is refused for it.
        let sized = |size| Index::read(&*small, size, STORE_PATH, "site");
        assert!(sized(MAX_SITE_BYTES).is_ok());
        let error = sized(MAX_SITE_BYTES + 1).unwrap_err().to_string();
        assert_eq!(error, "The site has 257 MiB. The limit is 256 MiB.");
        let error = sized(310 * MIB).unwrap_err().to_string();
        assert_eq!(error, "The site has 310 MiB. The limit is 256 MiB.");

        // Four folders of 254 bytes with their `/`, and a file.
        let deep = |last: usize| {
            let node = directory(&[("f".repeat(last), file(b"x"))]);
            let folder = "d".repeat(254);
            nar((0..4).fold(node, |node, _| directory(&[(&folder, node)])))
        };
        let last = MAX_SITE_PATH - 4 * 255;
        assert!(read(&deep(last)).is_ok());
        assert_eq!(
            refusal(&deep(last + 1)),
            "The path of `fffff` has 1,025 bytes. The limit is 1,024."
        );

        // Files, folders and links count alike.
        let many = |count: usize| {
            let files = (0..count - 2).map(|n| (format!("{n:05}"), file(b"")));
            let mut files: Vec<_> = files.collect();
            files.push(("empty".into(), directory::<&str>(&[])));
            files.push(("link".into(), link(b"empty")));
            nar(directory(&files))
        };
        let index = read(&many(MAX_SITE_ENTRIES)).unwrap();
        assert!(matches!(index.lookup("/00000", false), Answer::File(_)));
        assert_eq!(
            refusal(&many(24_112)),
            "The site has 24,112 files and folders. The limit is 20,000."
        );
        assert!(read(&many(MAX_SITE_ENTRIES + 1)).is_err());
    }

    #[test]
    fn a_request_path_only_finds_what_the_index_has() {
        let nar = site(&[
            ("404.html", file(b"nothing")),
            ("a b", directory(&[("caf\u{e9}.html", file(b"coffee"))])),
            ("back\\slash", directory::<&str>(&[])),
            ("docs", directory(&[("index.html", file(b"docs"))])),
            ("evil.example", directory::<&str>(&[])),
            ("index.html", file(b"home")),
            ("v1.2", file(b"")),
        ]);
        let index = read(&nar).unwrap();
        // As the server reads it from its database.
        let index: Index = serde_json::from_str(&serde_json::to_string(&index).unwrap()).unwrap();
        for (path, expected) in [
            ("/", "home"),
            ("/index.html", "home"),
            ("/docs/", "docs"),
            ("/a%20b/caf%C3%A9.html", "coffee"),
            ("/v1.2", ""),
        ] {
            assert_eq!(body(&nar, &index, path), expected.as_bytes(), "{path}");
        }
        for (path, location) in [
            ("/docs", "/docs/"),
            ("/a%20b", "/a%20b/"),
            ("/evil.example", "/evil.example/"),
            ("/back\\slash", "/back%5Cslash/"),
        ] {
            let expected = Answer::Redirect(location.into());
            assert_eq!(index.lookup(path, true), expected, "{path}");
        }
        let missing = index.lookup("/nothing.html", true);
        let Answer::NotFound(Some(page)) = &missing else {
            panic!("no page: {missing:?}");
        };
        assert_eq!(page.name, "404.html");
        for path in [
            "",
            "docs",
            "/..",
            "/docs/..",
            "/docs/../index.html",
            "/%2e%2e",
            "/docs/%2e%2e/index.html",
            "/%2e%2e%2findex.html",
            "/docs%2Findex.html",
            "/docs%252Findex.html",
            "/index.html%00",
            "/%00.html",
            "/%ff",
            "//evil.example",
            "//docs/index.html",
            "/docs//index.html",
            "/\\evil.example",
            "/docs\\index.html",
            "/index.html/x.html",
            "/DOCS/index.html",
        ] {
            assert_eq!(index.lookup(path, false), missing, "{path}");
            assert_eq!(index.lookup(path, true), missing, "{path}, spa");
        }
        // With `spa`, a path without a dot at its end is one of the app's.
        for path in [
            "/users/7",
            "/v1.2/",
            "/evil.example/",
            "/a%20b/new",
            "/index.html/",
        ] {
            assert_eq!(index.lookup(path, false), missing, "{path}");
            assert_eq!(index.lookup(path, true), index.lookup("/", false), "{path}");
        }
        let bare = read(&site(&[("a", file(b""))])).unwrap();
        for path in ["/", "/b", "/b.html"] {
            assert_eq!(bare.lookup(path, true), Answer::NotFound(None), "{path}");
        }
    }

    #[test]
    fn a_nar_is_read_in_large_pieces() {
        struct Counted<'a>(&'a [u8], &'a mut usize);
        impl Read for Counted<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                *self.1 += 1;
                self.0.read(buffer)
            }
        }
        let files: Vec<_> = (0..1000).map(|n| (format!("{n:03}"), file(b"x"))).collect();
        let nar = nar(directory(&files));
        let mut reads = 0;
        let counted = Counted(&nar, &mut reads);
        Index::read(counted, nar.len() as u64, STORE_PATH, "site").unwrap();
        assert!(reads < nar.len() / 4096, "{reads} reads");
    }

    #[test]
    fn a_large_site_is_indexed_quickly() {
        // Every link leads through all folders to the first file, and there are as many as may be.
        let folders = 200;
        let target = "d/".repeat(folders) + "f";
        let deep = (1..folders).fold(directory(&[("f", file(b"x"))]), |node, _| {
            directory(&[("d", node)])
        });
        let mut entries = vec![("d".to_owned(), deep)];
        entries.extend(
            (folders + 1..MAX_SITE_ENTRIES).map(|n| (format!("l{n:05}"), link(target.as_bytes()))),
        );
        let links = nar(directory(&entries));

        let body = [b'x'; 4096];
        let folder = |_| {
            let files = (0..199).map(|n| (format!("page-{n:03}.html"), file(&body)));
            directory(&files.collect::<Vec<_>>())
        };
        let folders = (0..100).map(|n| (format!("section-{n:02}"), folder(n)));
        let files = nar(directory(&folders.collect::<Vec<_>>()));

        for (what, nar) in [("files", files), ("links", links)] {
            let started = shelter_testing::thread_time();
            let index = read(&nar).unwrap();
            let elapsed = shelter_testing::thread_time() - started;
            let json = serde_json::to_string(&index).unwrap();
            println!(
                "{} {what}: {elapsed:?}, {} KiB of JSON, {} KiB of memory",
                index.entries.len() - 1,
                json.len() >> 10,
                index.memory() >> 10
            );
            assert!(elapsed < std::time::Duration::from_secs(2), "{elapsed:?}");
        }
    }
}
