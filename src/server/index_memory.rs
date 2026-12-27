//! How much memory the index of a pack takes: the one estimate for every limit of it.
//!
//! The bytes of an index on disk say little about that. An object has about 40 bytes there and
//! several hundred while the server works on it, and a commit can name a thousand trees. So the
//! server counts what an index has, and never its size:
//!
//! * while an upload is decoded, for each object as it comes;
//! * in the head of each pack file ([`crate::server::pack_file`]), so that it is known before the
//!   index is read: for the packs that a request names, the check and the publishing of a push, the
//!   load of a project, and a compaction.
//!
//! The estimate is for the most that one of those holds at any time, tables that grow included. Three
//! hold it up to twice: the check of a push, which remembers the objects that it saw, the publishing,
//! for which the project and the push have a copy each, and a compaction. The test
//! `indexes_take_no_more_memory_than_their_estimate` measures all of them.

use shelter_proto::pb;

/// An object: its places in the pack and in the tables of objects.
const OBJECT: u64 = 320;

/// The delta that an object has besides.
const DELTA: u64 = 96;

/// A commit besides its text and its lists: the fields, and its places in the commit graph.
const COMMIT: u64 = 1024;

/// An ID or a label in the lists of a commit.
const LISTED: u64 = 96;

/// Each byte of text is there decoded, and as it is in the file.
const TEXT: u64 = 2;

/// The bytes that one byte of a commit can become: the replacement character for one that is not
/// UTF-8 has three.
const DECODED: u64 = 3;

pub fn of_object(has_delta: bool) -> u64 {
    OBJECT + if has_delta { DELTA } else { 0 }
}

/// What a commit takes besides [`of_object`].
pub fn of_commit(commit: &pb::Commit) -> u64 {
    let ids = commit.parents.len() + commit.root_tree.len() + commit.extra_trees.len();
    let labels = &commit.conflict_labels;
    let people = [&commit.author, &commit.committer].into_iter().flatten();
    let text = commit.description.len()
        + labels.iter().map(String::len).sum::<usize>()
        + people
            .map(|who| who.name.len() + who.email.len())
            .sum::<usize>();
    COMMIT + (ids + labels.len()) as u64 * LISTED + text as u64 * TEXT
}

/// The most that [`of_commit`] can be for commits that have `bytes` together.
pub fn of_commits_at_most(count: u64, bytes: u64) -> u64 {
    // An ID has at least 41 bytes there, and a commit has no more labels than trees.
    count * (COMMIT + 2 * LISTED) + bytes * DECODED * TEXT
}

pub fn of_index(index: &pb::PackIndex) -> u64 {
    let objects = index.entries.iter();
    let commits = index.commits.iter().filter_map(|c| c.commit.as_ref());
    objects
        .map(|entry| of_object(!entry.delta_base_id.is_empty()))
        .sum::<u64>()
        + commits.map(of_commit).sum::<u64>()
}
