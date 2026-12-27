//! The JSON REST API below [`REST_PREFIX`]: the request bodies a client sends and the response
//! fields it reads. Names are snake_case on the wire, except in a [`Release`], a [`Collaborator`],
//! and a [`ProjectInvite`]. Responses carry
//! more fields than these types declare; deserializing ignores the rest.

use std::fmt;
use std::ops::Deref;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};

/// Prefix of the JSON REST API, relative to the server root.
pub const REST_PREFIX: &str = "/api/v1";

/// The `author` filter of a proposal list that names the caller.
pub const AUTHOR_CALLER: &str = "@me";

/// The URL of a REST resource: `{server}/api/v1/{path}`. A trailing slash on `server` is ignored.
pub fn rest_url(server: &str, path: &str) -> String {
    format!("{}{REST_PREFIX}/{path}", server.trim_end_matches('/'))
}

/// `text` without control characters (C0, DEL and C1) other than newline and tab.
pub fn strip_controls(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect()
}

/// Whether `c` has no place in a text of one line, such as a title: a line break or any other
/// control character, tab included.
pub fn breaks_line(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// Whether `c` can change the order in which a terminal shows the text around it (the Unicode
/// property `Bidi_Control`).
fn reorders_text(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// `text` on one line: a line break or a tab becomes a space, and other control characters and
/// bidirectional ones are left out. So what it says can't pass for output of its own.
pub fn one_line(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\t' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}' => Some(' '),
            c if c.is_control() || reorders_text(c) => None,
            c => Some(c),
        })
        .collect()
}

/// Reads a server-supplied text of several lines, stripped by [`strip_controls`].
fn lines<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(strip_controls(&String::deserialize(deserializer)?))
}

/// A server-supplied text of one line. Deserializing puts it through [`one_line`], so printing it
/// can neither inject terminal escape sequences nor forge a line of output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct Text(String);

impl Text {
    pub fn into_string(self) -> String {
        self.0
    }
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(Self(one_line(&text)))
    }
}

impl From<&str> for Text {
    fn from(text: &str) -> Self {
        Self(one_line(text))
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&self.0)
    }
}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

/// The JSON body of a REST error response; the code is also in
/// [`ERROR_CODE_HEADER`](crate::http::ERROR_CODE_HEADER).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestError {
    pub code: String,
    pub message: String,
}

/// An unknown value of one of the wire enums.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown {kind} {value:?} (expected one of {expected})")]
pub struct UnknownValue {
    kind: &'static str,
    value: String,
    expected: &'static str,
}

macro_rules! wire_enum {
    ($(#[$meta:meta])* $name:ident ($kind:literal) { $($(#[$variant_meta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($(#[$variant_meta])* $variant),+
        }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.pad(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = UnknownValue;

            fn from_str(value: &str) -> Result<Self, UnknownValue> {
                match value {
                    $($text => Ok(Self::$variant),)+
                    _ => Err(UnknownValue {
                        kind: $kind,
                        value: value.to_owned(),
                        expected: concat!($("`", $text, "` "),+),
                    }),
                }
            }
        }
    };
}

wire_enum! {
    /// The state of a proposal.
    ProposalState ("proposal state") {
        Draft => "draft",
        Open => "open",
        Merged => "merged",
        Closed => "closed",
    }
}

impl ProposalState {
    /// A draft or open proposal: its source ref may still change and its groups merge.
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Draft | Self::Open)
    }
}

wire_enum! {
    /// Where a proposal's changes come from.
    ProposalSourceKind ("proposal source kind") {
        /// A bookmark of the project.
        Bookmark => "bookmark",
        /// The proposal's own ref `pr-N`.
        Anonymous => "anonymous",
    }
}

wire_enum! {
    /// The state of a proposal's merge group.
    ProposalGroupState ("merge group state") {
        Open => "open",
        Draft => "draft",
        Merged => "merged",
    }
}

wire_enum! {
    /// Why the merge gates of a draft or open proposal cannot be evaluated.
    GateError ("gate error") {
        /// The target bookmark does not exist (or is conflicted).
        TargetMissing => "target_missing",
        /// The source ref does not exist (or is conflicted).
        SourceMissing => "source_missing",
        /// The stack cannot be read: too large, or its commits were pruned.
        StackUnavailable => "stack_unavailable",
    }
}

wire_enum! {
    /// What a link from one proposal to another means.
    ProposalLinkKind ("proposal link kind") {
        /// The proposal needs the other one to merge first.
        DependsOn => "depends_on",
        /// For context only.
        Related => "related",
    }
}

wire_enum! {
    /// The role of a collaborator, whose rights include those of the ones after it.
    ProjectRole ("role") {
        Admin => "admin",
        Maintainer => "maintainer",
        Contributor => "contributor",
    }
}

wire_enum! {
    /// The status of a sandbox check.
    CheckStatus ("check status") {
        Queued => "queued",
        Running => "running",
        Passed => "passed",
        Failed => "failed",
        TimedOut => "timed_out",
        /// It could not run.
        Error => "error",
    }
}

wire_enum! {
    /// What a [`WikiVersion`] names.
    WikiVersionKind ("wiki version kind") {
        /// The bookmark with the name of the release's tag. A response never has it for a
        /// published release.
        Tag => "tag",
        /// The bookmark `name`, whose current target the release shows.
        Bookmark => "bookmark",
        /// The change `name` as it was when the version was set. A request can name it with any
        /// revision of the wiki. A release that shows the change already keeps its commit, unless
        /// `name` is the ID of another commit of it.
        Change => "change",
        /// No version of the wiki.
        None => "none",
    }
}

/// The body of `POST …/projects/{owner}/{name}/proposals`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateProposal {
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Defaults to the project's default bookmark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_bookmark: Option<String>,
    #[serde(default)]
    pub draft: bool,
    /// Change IDs (reverse hex) of the cut points.
    #[serde(default)]
    pub cuts: Vec<String>,
    pub source: ProposalSource,
}

/// Where a new proposal's changes come from.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalSource {
    /// A bookmark on the server.
    Bookmark(String),
    /// An anonymous proposal's head and the uploaded packs that hold its new commits.
    Anonymous {
        head_commit_id: String,
        #[serde(default)]
        packs: Vec<String>,
    },
}

/// The body of `PATCH …/proposals/{n}`; absent fields stay unchanged.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProposalPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `draft`, `open` (also reopening a closed proposal), or `closed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ProposalState>,
}

impl ProposalPatch {
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.body.is_none() && self.state.is_none()
    }
}

/// A proposal in a list, and the head of its detail.
#[derive(Clone, Debug, Deserialize)]
pub struct ProposalSummary {
    /// The project-scoped number (`#N`).
    pub number: u64,
    pub title: Text,
    pub state: ProposalState,
    pub source_kind: ProposalSourceKind,
    /// The source bookmark, or `pr-N` for an anonymous proposal.
    pub source_ref: Text,
    pub to_bookmark: Text,
    /// The author's username.
    pub author: Text,
    /// The head of the stack (hex).
    pub head_commit_id: Option<String>,
    /// The latest revision's version; none before the server recorded the first.
    pub revision: Option<i64>,
    pub group_count: i64,
    pub merged_groups: i64,
    /// The next group to merge passes every gate for the caller.
    pub next_group_mergeable: bool,
    #[serde(default)]
    pub gate_error: Option<GateError>,
}

/// One page of a proposal list.
#[derive(Clone, Debug, Deserialize)]
pub struct ProposalPage {
    pub proposals: Vec<ProposalSummary>,
    /// More proposals follow this page.
    pub more: bool,
}

/// A proposal with its stack and merge groups.
#[derive(Clone, Debug, Deserialize)]
pub struct ProposalDetail {
    pub proposal: ProposalSummary,
    #[serde(deserialize_with = "lines")]
    pub body: String,
    /// The stack `base..head`, oldest first; empty when it could not be read.
    pub commits: Vec<ProposalCommit>,
    /// Merged groups in merge order, then the unmerged groups in merge order.
    pub groups: Vec<ProposalGroup>,
}

/// A commit of a proposal's stack.
#[derive(Clone, Debug, Deserialize)]
pub struct ProposalCommit {
    pub commit_id: Text,
    /// Reverse hex.
    pub change_id: Text,
    /// The first line of the description.
    pub description: Text,
    pub conflicted: bool,
}

/// A merge group of a proposal.
#[derive(Clone, Debug, Deserialize)]
pub struct ProposalGroup {
    #[serde(default)]
    pub title: Option<Text>,
    pub state: ProposalGroupState,
    /// The group's changes (reverse hex), oldest first.
    pub change_ids: Vec<String>,
    /// The group's last commit.
    pub tip_commit_id: Option<String>,
    /// Usernames whose latest reviews approve exactly the group's commits.
    pub approved_by: Vec<Text>,
    pub merged_head_commit_id: Option<String>,
}

/// The body of `POST …/proposals/{n}/links`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddProposalLink {
    /// The proposal to link to: `owner/name#N`, or `#N` in the same project.
    pub to: String,
    pub kind: ProposalLinkKind,
}

/// The links of a proposal (`…/proposals/{n}/links`), each list with `depends_on` links first.
#[derive(Clone, Debug, Deserialize)]
pub struct ProposalLinks {
    /// The proposal's own links: what it depends on or relates to.
    pub outgoing: Vec<ProposalLink>,
    /// The links of other proposals to it: what depends on it or relates to it.
    pub incoming: Vec<ProposalLink>,
    /// Its own links that `outgoing` leaves out.
    #[serde(default)]
    pub hidden: HiddenLinks,
}

/// How many links of each kind a proposal has to proposals in projects that the user can't read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct HiddenLinks {
    pub depends_on: u64,
    pub related: u64,
}

/// A link of a proposal, described by the proposal at its other end.
#[derive(Clone, Debug, Deserialize)]
pub struct ProposalLink {
    pub kind: ProposalLinkKind,
    /// The path of the other proposal's project.
    pub path: Text,
    pub number: u64,
    pub title: Text,
    pub state: ProposalState,
    /// The check of its latest revision's head; `None` when none ran or waits to.
    #[serde(default)]
    pub checks: Option<CheckStatus>,
}

/// One Shelter-hosted flake input pinned by a proposal (`GET …/proposals/{n}/pins`).
#[derive(Clone, Debug, Deserialize)]
pub struct ProposalPinEntry {
    pub input: Text,
    pub project_path: Text,
    pub rev: String,
    pub status: String,
    #[serde(default)]
    pub proposal_number: Option<u64>,
    #[serde(default)]
    pub proposal_title: Option<Text>,
    #[serde(default)]
    pub target_commit_id: Option<String>,
    #[serde(default)]
    pub can_update: bool,
    /// The command that updates the pin, if the caller has to push the update.
    #[serde(default)]
    pub update_command: Option<Text>,
    #[serde(default)]
    pub has_depends_on_link: bool,
    #[serde(default)]
    pub warning: Option<Text>,
    pub summary: Text,
}

/// Pinned Shelter flake inputs of a proposal (`GET …/proposals/{n}/pins`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ProposalPinsView {
    #[serde(default)]
    pub pins: Vec<ProposalPinEntry>,
    #[serde(default)]
    pub warnings: Vec<Text>,
    #[serde(default)]
    pub manual_only: bool,
}

/// The plan of merging a proposal with everything it depends on
/// (`POST …/proposals/{n}/merge-set?dry_run=true`).
#[derive(Clone, Debug, Deserialize)]
pub struct MergeSetPlan {
    /// In merge order: the dependencies first, the proposal itself last.
    pub proposals: Vec<PlannedMerge>,
    /// Every one of them can merge.
    pub ready: bool,
}

/// A proposal of a [`MergeSetPlan`].
#[derive(Clone, Debug, Deserialize)]
pub struct PlannedMerge {
    /// The path of its project.
    pub path: Text,
    pub number: u64,
    pub title: Text,
    pub state: ProposalState,
    pub to_bookmark: Text,
    /// The head the merge lands (hex), for [`ConfirmedMerge`].
    pub head_commit_id: Option<String>,
    /// Why the set stops before this proposal, for an update of a pin; `None` if it doesn't.
    #[serde(default)]
    pub pin_update_after: Option<Text>,
    /// Why it can't merge; `None` when it is ready.
    pub error: Option<MergeFailure>,
}

/// Why a proposal of a set can't merge or didn't: the error of a single merge.
#[derive(Clone, Debug, Deserialize)]
pub struct MergeFailure {
    pub code: Text,
    pub message: Text,
}

/// The body of `POST …/proposals/{n}/merge-set`: the proposals of the plan, in its order.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeSetRequest {
    pub proposals: Vec<ConfirmedMerge>,
}

/// A proposal to merge at the head that the plan showed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfirmedMerge {
    pub path: String,
    pub number: u64,
    pub head_commit_id: String,
}

/// What `POST …/proposals/{n}/merge-set` did.
#[derive(Clone, Debug, Deserialize)]
pub struct MergeSetResult {
    /// The proposals that merged, in that order.
    pub merged: Vec<SetProposal>,
    /// The merge that failed and stopped the set; `None` when the whole set merged.
    pub failed: Option<FailedMerge>,
    /// The proposals after the failed one.
    pub not_tried: Vec<SetProposal>,
}

/// A proposal in a [`MergeSetResult`].
#[derive(Clone, Debug, Deserialize)]
pub struct SetProposal {
    /// The path of its project.
    pub path: Text,
    pub number: u64,
    pub title: Text,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FailedMerge {
    pub proposal: SetProposal,
    pub error: MergeFailure,
}

/// The version of a project's wiki that a release shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiVersion {
    pub kind: WikiVersionKind,
    /// Only for a bookmark or a change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Text>,
}

/// The body of `PATCH …/releases/{tag}` that sets the wiki version of a release, also of a
/// published one, which takes no other field.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetReleaseWiki {
    pub wiki: WikiVersion,
}

/// A release (`…/releases/{tag}`).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    pub tag: Text,
    pub title: Text,
    /// What a draft chose, or what a published release shows; none without a version.
    pub wiki: Option<WikiVersion>,
    /// The commit of the wiki that a published release shows now.
    pub wiki_commit: Option<ReleaseCommit>,
    /// Nobody may have reviewed `wiki_commit`: neither the wiki's trunk nor merged proposals have
    /// all of its history.
    #[serde(default)]
    pub wiki_unreviewed: bool,
}

/// A commit of a [`Release`].
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseCommit {
    pub commit_id: Text,
    /// Reverse hex.
    pub change_id: Text,
}

/// The username that names the caller in `DELETE …/collaborators/{username}`, which leaves.
pub const COLLABORATOR_CALLER: &str = "@me";

/// Who works on a project (`…/collaborators`).
#[derive(Clone, Debug, Deserialize)]
pub struct Collaborators {
    pub owner: Option<ProjectOwner>,
    /// The collaborators, then the open invites, each by username.
    pub people: Vec<Collaborator>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectOwner {
    pub username: Text,
    pub display_name: Text,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Collaborator {
    pub username: Text,
    pub display_name: Text,
    pub role: ProjectRole,
    /// The invite isn't accepted, so the role gives no access yet.
    pub pending_invite: bool,
}

/// The body of `POST …/collaborators`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InviteCollaborator {
    pub username: String,
    pub role: ProjectRole,
}

/// The body of `PATCH …/collaborators/{username}`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangeCollaborator {
    pub role: ProjectRole,
}

/// An open invite of the caller to a project (`…/user/project-invites`).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInvite {
    pub id: Text,
    pub path: Text,
    pub role: ProjectRole,
    /// RFC 3339.
    pub created_at: Text,
}

/// The body of `POST …/user/project-invites/{id}`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnswerInvite {
    pub accept: bool,
}

/// A signing key of the caller (`…/user/signing-keys`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SigningKey {
    pub id: Text,
    pub title: Text,
    /// The OpenSSH algorithm name, such as `ssh-ed25519`.
    pub key_type: Text,
    /// `SHA256:<unpadded base64>`.
    pub fingerprint: Text,
    /// RFC 3339.
    pub created_at: Text,
}

/// What to sign with a key before adding it (`GET …/user/signing-keys/challenge`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SigningKeyChallenge {
    /// One line. It starts with the origin of the server and a space.
    pub challenge: String,
}

/// The body of `POST …/user/signing-keys`. The key is the one that made the signature.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddSigningKey {
    #[serde(default)]
    pub title: String,
    /// The [`SigningKeyChallenge::challenge`] that was signed.
    pub challenge: String,
    /// The armored SSH signature (`ssh-keygen -Y sign`) of the challenge, without a line break
    /// after it, in the namespace [`SIGNING_KEY_NAMESPACE`](crate::http::SIGNING_KEY_NAMESPACE).
    pub signature: String,
}

/// The answer of `DELETE …/user/token`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EndedToken {
    /// Whether the token was one of `shl auth login`, which is revoked now. Any other may be in use
    /// elsewhere, and stays.
    pub revoked: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_control_characters() {
        assert_eq!(
            strip_controls("a\u{1b}[31mb\u{7}\u{7f}\u{9b}c\n\td\r"),
            "a[31mbc\n\td"
        );
        let summary: ProposalSummary = serde_json::from_value(serde_json::json!({
            "number": 1, "title": "x\u{1b}]52;c;y\u{7}", "state": "open",
            "source_kind": "anonymous", "source_ref": "pr-1", "to_bookmark": "main",
            "author": "a\u{85}b", "head_commit_id": null, "revision": null,
            "group_count": 0, "merged_groups": 0, "next_group_mergeable": false,
        }))
        .unwrap();
        assert_eq!(&*summary.title, "x]52;c;y");
        assert_eq!(&*summary.author, "a b");
        assert_eq!(summary.state, ProposalState::Open);
        assert_eq!(summary.gate_error, None);
    }

    #[test]
    fn a_text_of_one_line_stays_on_it() {
        let forged = "Fix\n  depends on\u{2028}a\tb\u{202e}dehcraes\u{2066}\u{200f}\r\nc\u{1b}[2K";
        assert_eq!(one_line(forged), "Fix   depends on a bdehcraes c[2K");
        assert_eq!(&*Text::from(forged), one_line(forged));
        assert!(
            ['\n', '\r', '\t', '\u{85}', '\u{2029}', '\u{1b}']
                .into_iter()
                .all(breaks_line)
        );
        // Writing from right to left is fine in a title.
        assert!(!"שלום \u{200f}عالم 🎉".contains(breaks_line));
    }

    #[test]
    fn enums_round_trip_through_their_names() {
        for &state in ProposalState::ALL {
            assert_eq!(state.as_str().parse(), Ok(state));
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::json!(state.as_str())
            );
        }
        for &error in GateError::ALL {
            assert_eq!(
                serde_json::from_value::<GateError>(serde_json::json!(error.as_str())).unwrap(),
                error
            );
        }
        assert!("opened".parse::<ProposalState>().is_err());
    }
}
