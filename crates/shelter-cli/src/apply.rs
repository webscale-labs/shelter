//! `shl ci debug apply`: the edits of a debug VM, written to the working copy.
//!
//! Whoever has root in the VM chooses the paths and contents, so nothing here trusts them. A path
//! can't leave the working copy, name `.git` or `.jj`, or pass through a symlink, and files are
//! replaced, never written through. A file that differs from the source of the VM is left alone,
//! and with it everything else: an edit is applied as a whole or not at all. When a write fails
//! midway, the files that changed before it are changed back.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use jj_lib::repo_path::RepoPathBuf;

/// A file as the working copy or the VM has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    File { contents: Vec<u8>, executable: bool },
    Symlink(String),
}

/// A changed path: what the source of the VM had there, and what its workspace has. `None` is
/// nothing.
#[derive(Clone, Debug)]
pub struct Edit {
    pub path: String,
    pub base: Option<Entry>,
    pub new: Option<Entry>,
}

/// Whether a file system may take `component` for the directory `.git` or `.jj`: some ignore the
/// case, trailing dots and spaces, or invisible characters, and Windows has short names.
fn is_repo_dir(component: &str) -> bool {
    let name: String = component
        .chars()
        .filter(|c| {
            !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')
        })
        .collect::<String>()
        .to_lowercase();
    let name = name.trim_end_matches(['.', ' ']);
    matches!(name, ".git" | ".jj") || name.starts_with("git~") || name.starts_with("jj~")
}

/// The place of `path` in the working copy at `root`. Fails unless it is a plain relative path
/// outside `.git` and `.jj`.
fn destination(root: &Path, path: &str) -> anyhow::Result<PathBuf> {
    let refused = || format!("refusing the path {path:?}");
    if path.split('/').any(is_repo_dir) {
        bail!("{}: it is inside `.git` or `.jj`", refused());
    }
    let repo_path = RepoPathBuf::from_internal_string(path).with_context(refused)?;
    if repo_path.is_root() {
        bail!(refused());
    }
    repo_path.to_fs_path(root).with_context(refused)
}

/// Fails if a folder above `dest`, below `root`, is a symlink.
fn check_parents(root: &Path, dest: &Path) -> anyhow::Result<()> {
    let below = dest.strip_prefix(root)?;
    let mut dir = root.to_owned();
    for component in below.parent().into_iter().flat_map(Path::components) {
        dir.push(component);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_symlink() => bail!(
                "refusing to write {}: {} is a symlink",
                below.display(),
                dir.display()
            ),
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", dir.display()));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

/// What the working copy has at `dest`. A folder, or a path below a file, is nothing.
fn read(dest: &Path) -> anyhow::Result<Option<Entry>> {
    let failed = || format!("failed to read {}", dest.display());
    let meta = match fs::symlink_metadata(dest) {
        Ok(meta) => meta,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(err) => return Err(err).with_context(failed),
    };
    if meta.is_dir() {
        return Ok(None);
    }
    if meta.is_symlink() {
        let target = fs::read_link(dest).with_context(failed)?;
        let target = target.to_str().with_context(failed)?;
        return Ok(Some(Entry::Symlink(target.to_owned())));
    }
    if !meta.is_file() {
        bail!("{} is not a regular file", dest.display());
    }
    Ok(Some(Entry::File {
        contents: fs::read(dest).with_context(failed)?,
        #[cfg(unix)]
        executable: is_executable(&meta),
        #[cfg(not(unix))]
        executable: false,
    }))
}

/// Without the executable bit where the file system has none.
fn comparable(entry: Option<&Entry>) -> Option<Entry> {
    match entry.cloned() {
        #[cfg(not(unix))]
        Some(Entry::File { contents, .. }) => Some(Entry::File {
            contents,
            executable: false,
        }),
        entry => entry,
    }
}

/// The edits of `edits` that the working copy at `root` lacks, with their places. Fails if a path
/// is refused, or names every file that has changed since the VM's source.
fn plan(root: &Path, edits: &[Edit]) -> anyhow::Result<BTreeMap<PathBuf, Option<Entry>>> {
    let mut planned = BTreeMap::new();
    let mut diverged = Vec::new();
    for edit in edits {
        let dest = destination(root, &edit.path)?;
        check_parents(root, &dest)?;
        let local = read(&dest)?;
        if local == comparable(edit.new.as_ref()) {
            continue;
        }
        if local != comparable(edit.base.as_ref()) {
            diverged.push(edit.path.as_str());
        }
        planned.insert(dest, edit.new.clone());
    }
    // A folder gives way to a file only if the edits remove everything in it.
    for (dest, new) in &planned {
        if new.is_some() && dest.is_dir() && !fs::symlink_metadata(dest)?.is_symlink() {
            let mut dirs = vec![dest.clone()];
            while let Some(dir) = dirs.pop() {
                for item in fs::read_dir(&dir)? {
                    let item = item?;
                    if item.file_type()?.is_dir() {
                        dirs.push(item.path());
                    } else if !matches!(planned.get(&item.path()), Some(None)) {
                        let path = dest.strip_prefix(root)?.display();
                        bail!("refusing to replace the folder {path}, which has other files");
                    }
                }
            }
        }
    }
    for (dest, _) in planned.iter().filter(|(_, new)| new.is_some()) {
        if dest
            .ancestors()
            .skip(1)
            .any(|dir| matches!(planned.get(dir), Some(Some(_))))
        {
            let path = dest.strip_prefix(root)?.display();
            bail!("refusing to write {path}: a folder above it is a file or a symlink");
        }
    }
    if !diverged.is_empty() {
        bail!(
            "these files are not what the debug VM started from:\n  {}",
            diverged.join("\n  ")
        );
    }
    Ok(planned)
}

/// Removes the empty folders above `dest`, up to `root`.
fn remove_empty_parents(root: &Path, dest: &Path) {
    for dir in dest.ancestors().skip(1).take_while(|dir| *dir != root) {
        if fs::remove_dir(dir).is_err() {
            break;
        }
    }
}

fn write(root: &Path, dest: &Path, entry: &Entry) -> anyhow::Result<()> {
    // Again, since an edit before this one may have made a symlink.
    check_parents(root, dest)?;
    let parent = dest.parent().context("path has no parent directory")?;
    fs::create_dir_all(parent)?;
    if dest.is_dir() && !fs::symlink_metadata(dest)?.is_symlink() {
        fs::remove_dir_all(dest)?;
    }
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    let tmp = parent.join(format!(".{name}.shl{}", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        match entry {
            Entry::File {
                contents,
                executable,
            } => {
                use std::io::Write as _;
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt as _;
                    options.mode(if *executable { 0o777 } else { 0o666 });
                }
                #[cfg(not(unix))]
                let _ = executable;
                options.open(&tmp)?.write_all(contents)?;
            }
            #[cfg(unix)]
            Entry::Symlink(target) => std::os::unix::fs::symlink(target, &tmp)?,
            #[cfg(not(unix))]
            Entry::Symlink(_) => {
                return Err(std::io::Error::other("symlinks are not supported here"));
            }
        }
        // Replaces what is there, also a symlink, and never follows it.
        fs::rename(&tmp, dest)
    })();
    if result.is_err() {
        fs::remove_file(&tmp).ok();
    }
    result.with_context(|| format!("failed to write {}", dest.display()))
}

/// Edits that were not applied.
#[derive(Debug)]
pub struct Failure {
    pub error: anyhow::Error,
    /// The files that changed all the same, since they could not be changed back.
    pub changed: Vec<String>,
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            changed: vec![],
        }
    }
}

/// Makes `dest` what `entry` says, where `None` is nothing.
fn put(root: &Path, dest: &Path, entry: Option<&Entry>) -> anyhow::Result<()> {
    if let Some(entry) = entry {
        return write(root, dest, entry);
    }
    match fs::remove_file(dest) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            return Err(err).with_context(|| format!("failed to remove {}", dest.display()));
        }
        _ => {}
    }
    remove_empty_parents(root, dest);
    Ok(())
}

/// Writes `edits` to the working copy at `root`. Changes nothing if a path is refused, if a file
/// there is neither what the VM started from nor what it has now, or if a write fails. Gives the
/// number of paths that changed.
pub fn apply(root: &Path, edits: &[Edit]) -> Result<usize, Failure> {
    let planned = plan(root, edits)?;
    let mut before = Vec::with_capacity(planned.len());
    for dest in planned.keys() {
        before.push((dest, read(dest)?));
    }
    // Files go first, so that a folder can take the place of one, and the other way round.
    let removals = planned.iter().filter(|(_, new)| new.is_none());
    let writes = planned.iter().filter(|(_, new)| new.is_some());
    let result = removals
        .chain(writes)
        .try_for_each(|(dest, new)| put(root, dest, new.as_ref()));
    let Err(error) = result else {
        return Ok(planned.len());
    };
    let (absent, present): (Vec<_>, Vec<_>) = before.iter().partition(|(_, old)| old.is_none());
    let mut changed = vec![];
    for (dest, old) in absent.into_iter().chain(present) {
        let undone = match read(dest) {
            Ok(now) if now == *old => true,
            _ => put(root, dest, old.as_ref()).is_ok(),
        };
        if !undone {
            let path = dest.strip_prefix(root).unwrap_or(dest);
            changed.push(path.display().to_string());
        }
    }
    Err(Failure { error, changed })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn file(contents: &str) -> Option<Entry> {
        Some(Entry::File {
            contents: contents.into(),
            executable: false,
        })
    }

    fn edit(path: &str, base: Option<Entry>, new: Option<Entry>) -> Edit {
        Edit {
            path: path.into(),
            base,
            new,
        }
    }

    fn refused(root: &Path, edit: Edit) -> String {
        format!("{:#}", apply(root, &[edit]).unwrap_err().error)
    }

    #[test]
    fn refuses_paths_that_leave_the_tree_or_reach_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join(".git")).unwrap();
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a//b",
            ".git/config",
            ".GIT/hooks/pre-commit",
            "sub/.git",
            ".jj/repo/config.toml",
            ".Jj",
            ".git./config",
            ".g\u{200c}it/config",
            "git~1/config",
        ] {
            let err = refused(root, edit(path, None, file("x")));
            assert!(err.contains("refusing"), "{path:?}: {err}");
        }
        assert_eq!(fs::read_dir(root.join(".git")).unwrap().count(), 0);
        apply(root, &[edit(".gitignore", None, file("x"))]).unwrap();
    }

    #[test]
    fn never_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("root"), dir.path().join("outside"));
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("file"), "safe").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("file"), root.join("file")).unwrap();

        assert!(refused(&root, edit("link/file", file("safe"), file("x"))).contains("symlink"));
        // The link goes in the same edit as the file below it.
        let target = outside.to_str().unwrap().to_owned();
        let trick = [
            edit("new", None, Some(Entry::Symlink(target.clone()))),
            edit("new/file", None, file("x")),
        ];
        apply(&root, &trick).unwrap_err();
        // The link itself is replaced.
        let base = Some(Entry::Symlink(
            outside.join("file").to_str().unwrap().into(),
        ));
        apply(&root, &[edit("file", base, file("x"))]).unwrap();
        assert!(
            !fs::symlink_metadata(root.join("file"))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(outside.join("file")).unwrap(), "safe");
    }

    #[test]
    fn one_diverged_file_stops_the_whole_edit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a"), "1").unwrap();
        fs::write(root.join("b"), "mine").unwrap();
        fs::write(root.join("done"), "2").unwrap();
        let edits = [
            edit("a", file("1"), file("2")),
            edit("b", file("1"), None),
            edit("done", file("1"), file("2")),
        ];
        let err = format!("{:#}", apply(root, &edits).unwrap_err().error);
        assert!(err.contains("\n  b") && !err.contains("\n  a"), "{err}");
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "1");
        fs::write(root.join("b"), "1").unwrap();
        assert_eq!(apply(root, &edits).unwrap(), 2);
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "2");
        assert!(!root.join("b").exists());
    }

    #[test]
    fn a_failed_write_changes_everything_back() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["gone/only", "a", "locked/file"] {
            fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
            fs::write(root.join(name), "1").unwrap();
        }
        let set_mode = |mode| {
            fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o555);
        if fs::write(root.join("locked/probe"), "").is_ok() {
            return; // Root writes anyway.
        }
        let edits = [
            edit("a", file("1"), file("2")),
            edit("gone/only", file("1"), None),
            edit("gone", None, file("a file now")),
            edit("b/new", None, file("2")),
            edit("locked/file", file("1"), file("2")),
        ];
        let failure = apply(root, &edits).unwrap_err();
        set_mode(0o755);
        assert!(
            format!("{:#}", failure.error).contains("locked/file"),
            "{:#}",
            failure.error
        );
        assert!(failure.changed.is_empty(), "{:?}", failure.changed);
        for name in ["gone/only", "a", "locked/file"] {
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), "1", "{name}");
        }
        assert!(!root.join("b").exists());
        assert_eq!(apply(root, &edits).unwrap(), 5);
    }

    #[test]
    fn keeps_modes_symlinks_and_swaps_files_with_folders() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/inner"), "1").unwrap();
        fs::write(root.join("was-file"), "1").unwrap();
        let run = Entry::File {
            contents: b"#!/bin/sh\n".to_vec(),
            executable: true,
        };
        let edits = [
            edit("dir", None, file("now a file")),
            edit("dir/inner", file("1"), None),
            edit("link", None, Some(Entry::Symlink("run.sh".into()))),
            edit("run.sh", None, Some(run)),
            edit("was-file", file("1"), None),
            edit("was-file/inner", None, file("2")),
        ];
        assert_eq!(apply(root, &edits).unwrap(), 6);
        assert_eq!(fs::read_to_string(root.join("dir")).unwrap(), "now a file");
        assert_eq!(
            fs::read_to_string(root.join("was-file/inner")).unwrap(),
            "2"
        );
        assert_eq!(
            fs::read_link(root.join("link")).unwrap(),
            Path::new("run.sh")
        );
        let mode = fs::metadata(root.join("run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o100, 0);
        assert_eq!(apply(root, &edits).unwrap(), 0);
    }
}
