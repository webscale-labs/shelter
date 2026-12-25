//! The pages of a wiki in one commit: which files are pages, the address of each one, and what an
//! address finds.
//!
//! The page tree, the URLs, and the links between pages all use the rule of this module, so a page
//! that one of them shows is one that the others find.
//!
//! - **A page** is a file whose name ends in `.md`, also a conflicted one. Symlinks aren't
//!   followed, so they are no pages, and neither is what they point to under their name.
//! - **The page of a folder** is its `README.md`, or the first file by name that is spelled so in
//!   another case (`Readme.md`), if it has no `README.md`.
//! - **An address** is a `/`-separated path of the repository. `a/b` finds, in this order: the file
//!   `a/b` itself, which is a page only if its name ends in `.md`; the page `a/b.md`; the page of
//!   the folder `a/b`; the folder.
//! - **Each page has one address** of its own ([`Page::path`]), the shortest one that finds it: the
//!   folder for its page, and the file without `.md` for any other. Where something else has that
//!   address, it is the longer one. With `a/b.md` beside `a/b/README.md`, `a/b` is the first and
//!   `a/b/README` the second; with `LICENSE` beside `LICENSE.md`, the page is `LICENSE.md`.
//! - **An address has only names that a URL keeps** ([`is_url_segment`]). Browsers drop `.` and
//!   `..`, so the files `..md` and `...md` have the longer address, a link to a missing one leads
//!   there too ([`file_address`]), and a new page can't have such a name
//!   ([`names`](crate::server::repo::names)). A request for an address with such a name is refused.
//! - **Names are compared exactly**, as in the repository: upper and lower case differ, except in
//!   `README`, and spaces and other characters stand for themselves.

use std::collections::VecDeque;

use jj_lib::backend::CommitId;
use jj_lib::merge::Merge;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathComponent;
use jj_lib::tree::Tree;

use crate::server::error::ApiResult;
use crate::server::repo::files::{self, EntryKind};
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::merges;
use crate::server::repo::names::is_url_segment;
use crate::server::repo::snapshot::Snapshot;

/// Most pages that a [`Pages`] lists.
pub const MAX_PAGES: usize = 2_000;

/// Most directory entries that [`Snapshot::pages`] looks at.
const MAX_ENTRIES: usize = 20_000;

/// A page of a wiki.
#[treat::schema(module = "wiki", rename = "WikiPageEntry")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// Its address, `""` for the page of the root directory.
    pub path: String,
    /// Its file in the repository.
    pub file: String,
    /// It is the page of its folder.
    pub index: bool,
    pub conflicted: bool,
}

/// The pages of a commit, sorted by file.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Pages {
    pub pages: Vec<Page>,
    /// There are more pages. Those nearest to the root are listed.
    pub truncated: bool,
}

/// What an address finds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    Page(Page),
    /// A folder without a page of its own.
    Folder,
    /// A file that is no page, or a symlink or a submodule.
    File,
    Missing,
}

/// A directory of the commit.
struct Dir {
    path: String,
    tree: Merge<Tree>,
    /// A page beside the directory has its name (`b.md` beside `b`), and so its address.
    shadowed: bool,
}

impl Dir {
    fn kind(&self, name: &str) -> Option<EntryKind> {
        let name = RepoPathComponent::new(name).ok()?;
        files::entry_kind(&self.tree, name).map(|(kind, _)| kind)
    }

    /// Whether the directory has the page `{stem}.md`.
    fn has_page(&self, stem: &str) -> bool {
        let name = format!("{stem}.md");
        self.kind(&name).is_some_and(|kind| is_page(&name, kind))
    }

    /// The name of the page of the directory.
    fn index(&self) -> Option<String> {
        if self.has_page("README") {
            return Some("README.md".to_owned());
        }
        files::names(&self.tree)
            .iter()
            .map(|name| name.as_internal_str())
            .find(|name| {
                stem(name).is_some_and(|stem| stem.eq_ignore_ascii_case("README"))
                    && self.kind(name).is_some_and(|kind| is_page(name, kind))
            })
            .map(str::to_owned)
    }

    /// The page `name` of the directory.
    fn page(&self, name: &str, kind: EntryKind, index: bool) -> Page {
        let path = if index && !self.shadowed {
            self.path.clone()
        } else {
            let stem = stem(name).unwrap_or(name);
            let taken = !is_url_segment(stem)
                || self
                    .kind(stem)
                    .is_some_and(|kind| kind != EntryKind::Directory);
            join(&self.path, if taken { name } else { stem })
        };
        Page {
            path,
            file: join(&self.path, name),
            index,
            conflicted: kind == EntryKind::Conflict,
        }
    }

    async fn child(&self, name: &str) -> ApiResult<Option<Dir>> {
        let Ok(component) = RepoPathComponent::new(name) else {
            return Ok(None);
        };
        let tree = self.tree.sub_tree(component).await.map_err(backend_err)?;
        Ok(tree.map(|tree| Dir {
            path: join(&self.path, name),
            tree,
            shadowed: self.has_page(name),
        }))
    }
}

/// The file that a new page at `address` has, where [`Snapshot::find_pages`] finds `found`: the
/// address with `.md`, or the `README.md` of a folder. `None` if something else has the address.
///
/// The address finds the page once the file is there. Its own address can be a longer one.
pub fn new_page_file(address: &str, found: &Found) -> Option<String> {
    match found {
        Found::Missing => Some(match address.strip_suffix(".md") {
            Some(_) => address.to_owned(),
            None => format!("{address}.md"),
        }),
        Found::Folder => Some(join(address, "README.md")),
        Found::Page(_) | Found::File => None,
    }
}

/// The address that a page at the path `file` would have where nothing else is, or `file` if it is no
/// page.
pub fn file_address(file: &str) -> &str {
    let stem = file.strip_suffix(".md");
    stem.filter(|stem| is_url_segment(stem.rsplit('/').next().unwrap_or(stem)))
        .unwrap_or(file)
}

/// Whether the file at the path `file` would be a page, by its name.
pub fn is_page_file(file: &str) -> bool {
    stem(file.rsplit('/').next().unwrap_or(file)).is_some()
}

/// The name of the page file `name` without its ending; `None` for the name of another file.
fn stem(name: &str) -> Option<&str> {
    name.strip_suffix(".md").filter(|stem| !stem.is_empty())
}

fn is_page(name: &str, kind: EntryKind) -> bool {
    stem(name).is_some() && matches!(kind, EntryKind::File | EntryKind::Conflict)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

async fn root(repo: &ReadonlyRepo, commit: &CommitId) -> ApiResult<Dir> {
    let commit = repo.store().get_commit_async(commit).await;
    let tree = commit.map_err(backend_err)?.tree();
    // The folders to look at next are all in memory.
    job::count_reads(job::Reads::Diff);
    merges::check_width(&tree).await.map_err(backend_err)?;
    Ok(Dir {
        path: String::new(),
        tree: tree.trees().await.map_err(backend_err)?,
        shadowed: false,
    })
}

/// What `address` finds in the directory `dir`.
async fn find(mut dir: Dir, address: &str) -> ApiResult<Found> {
    let mut names = address
        .split('/')
        .filter(|name| !name.is_empty())
        .peekable();
    while let Some(name) = names.next() {
        job::check()?;
        if names.peek().is_none() {
            let own = dir.kind(name).filter(|kind| *kind != EntryKind::Directory);
            let file = match own {
                Some(kind) if !is_page(name, kind) => return Ok(Found::File),
                Some(kind) => Some((name.to_owned(), kind)),
                None if dir.has_page(name) => {
                    let name = format!("{name}.md");
                    dir.kind(&name).map(|kind| (name, kind))
                }
                None => None,
            };
            if let Some((name, kind)) = file {
                let index = dir.index().is_some_and(|index| index == name);
                return Ok(Found::Page(dir.page(&name, kind, index)));
            }
        }
        let Some(child) = dir.child(name).await? else {
            return Ok(Found::Missing);
        };
        dir = child;
    }
    let index = dir.index();
    let index = index.and_then(|name| dir.kind(&name).map(|kind| (name, kind)));
    Ok(match index {
        Some((name, kind)) => Found::Page(dir.page(&name, kind, true)),
        None => Found::Folder,
    })
}

impl Snapshot {
    /// The pages of `commit`.
    pub async fn pages(&self, commit: &CommitId) -> ApiResult<Pages> {
        let commit = commit.clone();
        let timeout = self.project.limits().revset_timeout;
        self.job(timeout, move |repo| async move {
            let mut dirs = VecDeque::from([root(&repo, &commit).await?]);
            let mut pages = Vec::new();
            let mut entries = 0;
            let mut truncated = false;
            // The directories nearest to the root come first, so that a cut list keeps their pages.
            'walk: while let Some(dir) = dirs.pop_front() {
                let index = dir.index();
                for name in files::names(&dir.tree) {
                    job::check()?;
                    let name = name.as_internal_str();
                    let Some(kind) = dir.kind(name) else {
                        continue;
                    };
                    entries += 1;
                    let page = is_page(name, kind);
                    if entries > MAX_ENTRIES || page && pages.len() == MAX_PAGES {
                        truncated = true;
                        break 'walk;
                    }
                    if page {
                        pages.push(dir.page(name, kind, index.as_deref() == Some(name)));
                    } else if kind == EntryKind::Directory {
                        dirs.extend(dir.child(name).await?);
                    }
                }
            }
            pages.sort_by(|a, b| a.file.cmp(&b.file));
            Ok(Pages { pages, truncated })
        })
        .await
    }

    /// What each of `addresses` finds in `commit`, in their order.
    pub async fn find_pages(
        &self,
        commit: &CommitId,
        addresses: Vec<String>,
    ) -> ApiResult<Vec<Found>> {
        let commit = commit.clone();
        let timeout = self.project.limits().revset_timeout;
        self.job(timeout, move |repo| async move {
            let mut found = Vec::with_capacity(addresses.len());
            for address in &addresses {
                // jj's store caches the trees.
                found.push(find(root(&repo, &commit).await?, address).await?);
            }
            Ok(found)
        })
        .await
    }

    /// Whether `address` finds a page in each of `commits`, in their order.
    pub async fn having_page(&self, commits: Vec<CommitId>, address: &str) -> ApiResult<Vec<bool>> {
        let address = address.to_owned();
        let timeout = self.project.limits().revset_timeout;
        self.job(timeout, move |repo| async move {
            let mut having = Vec::with_capacity(commits.len());
            for commit in &commits {
                let found = find(root(&repo, commit).await?, &address).await?;
                having.push(matches!(found, Found::Page(_)));
            }
            Ok(having)
        })
        .await
    }
}
