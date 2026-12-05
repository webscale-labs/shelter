//! Proposals tracked per Shelter remote, stored in
//! `.jj/repo/shelter/proposals.toml`:
//!
//! ```toml
//! [[remotes.origin.proposals]]
//! number = 42
//! last-seen-commit = "…"
//! ```
//!
//! A tracked proposal `#N` is fetched with every `shl fetch` and lives in
//! jj's view as the untracked remote bookmark `pr-N@<remote>`, mirrored as
//! the Git ref `refs/remotes/<remote>/pr-N`. `last-seen-commit` is the
//! target of `pr-N` this repository last saw on the server: the expected
//! value of the next compare-and-swap update.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use serde::Deserialize;
use serde::Serialize;
use shelter_proto::refs::is_proposal_ref_name;
use shelter_proto::refs::proposal_ref_name;

use crate::remotes::write_atomic;

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProposalsFile {
    #[serde(default)]
    remotes: BTreeMap<String, RemoteProposals>,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RemoteProposals {
    /// Sorted by number.
    #[serde(default)]
    proposals: Vec<TrackedProposal>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct TrackedProposal {
    /// The proposal's number (`#N`, its ref is `pr-N`).
    pub number: u64,
    /// Hex ID of the target of `pr-N` last seen on the server.
    pub last_seen_commit: String,
}

impl TrackedProposal {
    /// `pr-N`.
    pub fn ref_name(&self) -> String {
        proposal_ref_name(self.number)
    }

    pub fn last_seen_commit_id(&self) -> anyhow::Result<CommitId> {
        CommitId::try_from_hex(&self.last_seen_commit).with_context(|| {
            format!(
                "invalid last-seen-commit {:?} of proposal #{} in proposals.toml",
                self.last_seen_commit, self.number
            )
        })
    }
}

/// The number of the proposal ref `name` (`pr-N` → `N`).
pub fn proposal_number(name: &str) -> Option<u64> {
    if !is_proposal_ref_name(name) {
        return None;
    }
    name.strip_prefix("pr-")?.parse().ok()
}

fn proposals_path(repo_path: &Path) -> PathBuf {
    repo_path.join("shelter").join("proposals.toml")
}

impl ProposalsFile {
    pub fn load(repo_path: &Path) -> anyhow::Result<Self> {
        let path = proposals_path(repo_path);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Writes the file, or removes it when nothing is tracked.
    pub fn save(&self, repo_path: &Path) -> anyhow::Result<()> {
        let path = proposals_path(repo_path);
        if self.remotes.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    Err(err).with_context(|| format!("failed to remove {}", path.display()))
                }
                _ => Ok(()),
            };
        }
        let text = toml::to_string_pretty(self)?;
        write_atomic(&path, text.as_bytes())
    }

    /// The proposals tracked on `remote`, sorted by number.
    pub fn tracked(&self, remote: &str) -> &[TrackedProposal] {
        self.remotes
            .get(remote)
            .map_or(&[], |remote| remote.proposals.as_slice())
    }

    pub fn get(&self, remote: &str, number: u64) -> Option<&TrackedProposal> {
        self.tracked(remote)
            .iter()
            .find(|proposal| proposal.number == number)
    }

    /// Tracks proposal `number` on `remote`, last seen at `last_seen_commit`.
    pub fn track(&mut self, remote: &str, number: u64, last_seen_commit: &CommitId) {
        let proposals = &mut self.remotes.entry(remote.to_owned()).or_default().proposals;
        let tracked = TrackedProposal {
            number,
            last_seen_commit: last_seen_commit.hex(),
        };
        match proposals.binary_search_by_key(&number, |proposal| proposal.number) {
            Ok(index) => proposals[index] = tracked,
            Err(index) => proposals.insert(index, tracked),
        }
    }

    /// Stops tracking proposal `number` on `remote`. Returns whether it was
    /// tracked.
    pub fn untrack(&mut self, remote: &str, number: u64) -> bool {
        let Some(entry) = self.remotes.get_mut(remote) else {
            return false;
        };
        let before = entry.proposals.len();
        entry.proposals.retain(|proposal| proposal.number != number);
        let removed = entry.proposals.len() != before;
        if entry.proposals.is_empty() {
            self.remotes.remove(remote);
        }
        removed
    }

    /// Forgets every proposal tracked on `remote`.
    pub fn remove_remote(&mut self, remote: &str) {
        self.remotes.remove(remote);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(n: u8) -> CommitId {
        CommitId::from_bytes(&[n; 20])
    }

    #[test]
    fn round_trip_and_untrack() {
        let dir =
            std::env::temp_dir().join(format!("shelter-proposals-test-{}", std::process::id()));
        let mut file = ProposalsFile::load(&dir).unwrap();
        assert!(file.tracked("origin").is_empty());
        file.track("origin", 42, &commit(1));
        file.track("origin", 7, &commit(2));
        file.track("origin", 42, &commit(3));
        file.track("upstream", 1, &commit(4));
        file.save(&dir).unwrap();
        let text = std::fs::read_to_string(proposals_path(&dir)).unwrap();
        assert!(text.contains("[[remotes.origin.proposals]]"), "{text}");
        assert!(text.contains("last-seen-commit"), "{text}");

        let mut loaded = ProposalsFile::load(&dir).unwrap();
        assert_eq!(loaded, file);
        let numbers: Vec<u64> = loaded.tracked("origin").iter().map(|p| p.number).collect();
        assert_eq!(numbers, [7, 42]);
        let tracked = loaded.get("origin", 42).unwrap();
        assert_eq!(tracked.ref_name(), "pr-42");
        assert_eq!(tracked.last_seen_commit_id().unwrap(), commit(3));

        assert!(loaded.untrack("origin", 7));
        assert!(!loaded.untrack("origin", 7));
        assert!(loaded.untrack("origin", 42));
        assert!(loaded.tracked("origin").is_empty());
        loaded.remove_remote("upstream");
        loaded.save(&dir).unwrap();
        assert!(!proposals_path(&dir).exists());
        assert_eq!(ProposalsFile::load(&dir).unwrap(), ProposalsFile::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn numbers_of_proposal_refs() {
        assert_eq!(proposal_number("pr-42"), Some(42));
        assert_eq!(proposal_number("pr-0"), None);
        assert_eq!(proposal_number("pr-x"), None);
        assert_eq!(proposal_number("main"), None);
    }
}
