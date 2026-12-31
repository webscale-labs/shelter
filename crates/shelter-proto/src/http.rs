//! HTTP-level constants and URL helpers shared by client and server.

/// Root of the protocol's API paths. Each protocol version lives below it
/// (`/api/shelter/v{N}`); the rest of `/api/` belongs to the server's other
/// APIs.
pub const API_ROOT: &str = "/api/shelter";

/// Prefix of every API endpoint of this protocol version. The API version
/// lives only in this path.
pub const API_PREFIX: &str = "/api/shelter/v1";

/// Protobuf-encoded request/response bodies, including `Error` bodies.
pub const CONTENT_TYPE_PROTOBUF: &str = "application/x-protobuf";

/// A bare pack (`POST .../packs` request body).
pub const CONTENT_TYPE_PACK: &str = "application/x-shelter-pack";

/// A length-delimited `FetchResponseHeader` followed by a pack.
pub const CONTENT_TYPE_FETCH: &str = "application/x-shelter-fetch";

/// Raw object payloads returned by the object endpoint.
pub const CONTENT_TYPE_OBJECT: &str = "application/octet-stream";

/// Response header carrying a machine-readable error code on failures.
pub const ERROR_CODE_HEADER: &str = "shelter-error-code";

/// Capability: a fetch response may end with an abort record that carries
/// the server's error (see `pack::abort_record`).
pub const CAPABILITY_ABORT_RECORD: &str = "abort-record";

/// Capability: the server hosts proposals: `View.proposals`,
/// `FetchRequest.proposals` and `PushRequest.proposals` (§2.10). A client
/// must not send proposal requests to a server that doesn't advertise it.
pub const CAPABILITY_PROPOSALS: &str = "proposals";

/// Capability: deleting a project schedules its deletion, which can be cancelled (§5.14, §5.15).
/// A server without it deletes the project at once.
pub const CAPABILITY_SCHEDULED_DELETION: &str = "scheduled-deletion";

/// Most commit IDs in one `has` request.
pub const MAX_HAS_IDS: usize = 50_000;

/// Most ref updates in one push.
pub const MAX_PUSH_UPDATES: usize = 10_000;

/// Most packs that a push names, and most `?base=` of an upload.
pub const MAX_PUSH_PACKS: usize = 4_096;

/// Most bookmarks and tags of a project together. Each operation records all of them.
pub const MAX_PROJECT_REFS: usize = 50_000;

/// The OAuth client ID of `shl` in the device authorization grant (RFC 8628).
pub const DEVICE_CLIENT_ID: &str = "shl";

/// The one scope `shl` asks for. Tokens are not limited by scope: it only names the access.
pub const DEVICE_SCOPE: &str = "api";

/// The SSH signature namespace in which a user signs the server's challenge with a signing key that
/// they add.
pub const SIGNING_KEY_NAMESPACE: &str = "shelter-signing-key";

/// The device authorization endpoint, relative to the server root.
pub const DEVICE_CODE_PATH: &str = "/api/device/code";

/// The device token endpoint, relative to the server root.
pub const DEVICE_TOKEN_PATH: &str = "/api/device/token";

/// Error codes (`Error.code`, [`ERROR_CODE_HEADER`]) that clients act on; see the protocol
/// specification's error table for when each is raised.
pub mod error_code {
    /// A push or a merge deletes a bookmark that a release pins, or a merge moves one that isn't
    /// its target.
    pub const BOOKMARK_PINNED: &str = "bookmark_pinned";
    pub const CLONE_EXPIRED: &str = "clone_expired";
    pub const FORBIDDEN: &str = "forbidden";
    pub const KEY_EXISTS: &str = "key_exists";
    pub const MISSING_OBJECT: &str = "missing_object";
    /// A push adds a path longer than `walk::MAX_PATH_BYTES`.
    pub const PATH_TOO_LONG: &str = "path_too_long";
    /// The server still checks the packs that a push or a proposal names. The same request again
    /// gets the result once there is one.
    pub const PACKS_CHECKING: &str = "packs_checking";
    pub const PROJECT_EXISTS: &str = "project_exists";
    /// Other projects in use take all the memory for projects; the answer has a `Retry-After`.
    pub const PROJECTS_BUSY: &str = "projects_busy";
    pub const PROJECT_ID_MISMATCH: &str = "project_id_mismatch";
    pub const PROJECT_NOT_FOUND: &str = "project_not_found";
    /// The server was restored from a backup, and nobody confirmed the token since.
    pub const TOKEN_PAUSED: &str = "token_paused";
    pub const TOO_LARGE: &str = "too_large";
    /// A push would give the project more bookmarks and tags than [`MAX_PROJECT_REFS`](super::MAX_PROJECT_REFS).
    pub const TOO_MANY_REFS: &str = "too_many_refs";
    /// A push adds a commit with more parents than `walk::MAX_PARENTS`.
    pub const TOO_MANY_PARENTS: &str = "too_many_parents";
    /// A push adds a conflicted commit with more sides than `walk::MAX_CONFLICT_SIDES`.
    pub const TOO_MANY_SIDES: &str = "too_many_sides";
    /// A push adds a folder nested deeper than `walk::MAX_TREE_DEPTH`.
    pub const TREE_TOO_DEEP: &str = "tree_too_deep";
    /// A push lands conflicted commits on a protected bookmark (the default one, or one that a
    /// release pins) against its rules.
    pub const TRUNK_RULE: &str = "trunk_rule";
    /// A push creates, moves or deletes a protected bookmark without the right to.
    pub const TRUNK_PUSH_FORBIDDEN: &str = "trunk_push_forbidden";
    pub const UNKNOWN_PACK: &str = "unknown_pack";
    /// A push lands commits without a verified signature on a protected bookmark that requires
    /// them.
    pub const UNSIGNED_COMMITS: &str = "unsigned_commits";
    /// The caller's uploads that no push published take too much room.
    pub const UPLOAD_QUOTA: &str = "upload_quota";
    /// The caller sends too much at once; the answer has a `Retry-After`.
    pub const UPLOADS_BUSY: &str = "uploads_busy";
}

/// Validates one segment of a project path.
///
/// Segments are 1-100 characters from `[A-Za-z0-9._-]`, do not start with a
/// `.` and do not end with `.git` (to avoid confusion with Git hosts).
pub fn is_valid_project_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 100
        && !segment.starts_with('.')
        && !segment.ends_with(".git")
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validates a project path: `owner/name`, two valid segments separated by a
/// single slash, or `owner/name+slug` for a subproject of `owner/name`.
///
/// A slug is 1-32 characters from `[a-z0-9-]` and starts with a letter. A valid
/// slug need not name a [`SubprojectKind`].
pub fn is_valid_project_path(path: &str) -> bool {
    let (project, slug) = match split_subproject_path(path) {
        Some((parent, slug)) => (parent, Some(slug)),
        None => (path, None),
    };
    slug.is_none_or(is_valid_subproject_slug)
        && project.split_once('/').is_some_and(|(owner, name)| {
            is_valid_project_segment(owner) && is_valid_project_segment(name)
        })
}

fn is_valid_subproject_slug(slug: &str) -> bool {
    slug.len() <= 32
        && slug.starts_with(|c: char| c.is_ascii_lowercase())
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Splits the valid path of a subproject into the path of its parent project
/// and its slug. `None` for the path of an ordinary project.
pub fn split_subproject_path(path: &str) -> Option<(&str, &str)> {
    path.split_once('+')
}

/// What a subproject is for, named by the slug of its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubprojectKind {
    Wiki,
}

impl SubprojectKind {
    /// The kind that `slug` names. `None` for any other slug, which may still
    /// be part of a valid path.
    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "wiki" => Some(Self::Wiki),
            _ => None,
        }
    }
}

/// Builds the URL of a project endpoint:
/// `{server}/api/shelter/v1/projects/{owner}/{name}`, followed by
/// `/{endpoint}` when `endpoint` is non-empty. A trailing slash on `server` is
/// ignored.
pub fn project_api_url(server: &str, project_path: &str, endpoint: &str) -> String {
    let server = server.trim_end_matches('/');
    let mut url = format!("{server}{API_PREFIX}/projects/{project_path}");
    if !endpoint.is_empty() {
        url.push('/');
        url.push_str(endpoint);
    }
    url
}

/// Validates a bookmark or tag name.
///
/// Every name must be usable as a Git ref, because the CLI mirrors
/// remote-tracking bookmarks as `refs/remotes/<remote>/<name>` (which is what
/// keeps colocated workspaces working). The rules are those of
/// `git check-ref-format --branch`, plus a few of Shelter's own so names are
/// safe in URLs, storage keys and command lines:
///
/// - 1-255 bytes;
/// - `/`-separated components, none empty (no leading, trailing or doubled
///   `/`), none starting with `.` or ending with `.lock`, and none longer than
///   250 bytes: Git writes `<component>.lock`, and file systems take 255;
/// - no `..`, no `@{`, not exactly `@` or `HEAD`, not ending with `.`;
/// - no control characters, whitespace (Unicode included), or any of
///   `~ ^ : ? * [ \`;
/// - not starting with `-`.
pub fn is_valid_ref_name(name: &str) -> bool {
    const FORBIDDEN: &[char] = &['~', '^', ':', '?', '*', '[', '\\'];
    !name.is_empty()
        && name.len() <= 255
        && name != "@"
        && name != "HEAD"
        && !name.starts_with('-')
        && !name.ends_with('.')
        && !name.contains("..")
        && !name.contains("@{")
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || FORBIDDEN.contains(&c))
        && name.split('/').all(|component| {
            !component.is_empty()
                && component.len() <= 250
                && !component.starts_with('.')
                && !component.ends_with(".lock")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_segments() {
        assert!(is_valid_project_segment("shelter"));
        assert!(is_valid_project_segment("my_repo-2.0"));
        assert!(is_valid_project_segment("-"));
        assert!(!is_valid_project_segment(""));
        assert!(!is_valid_project_segment(".hidden"));
        assert!(!is_valid_project_segment(".repo"));
        assert!(!is_valid_project_segment("repo.git"));
        assert!(!is_valid_project_segment("a/b"));
        assert!(!is_valid_project_segment("a b"));
        assert!(!is_valid_project_segment("shelter+wiki"));
    }

    #[test]
    fn project_paths() {
        assert!(is_valid_project_path("alice/project"));
        assert!(is_valid_project_path("alice/-"));
        assert!(!is_valid_project_path("org/team/project"));
        assert!(!is_valid_project_path("alice"));
        assert!(!is_valid_project_path(""));
        assert!(!is_valid_project_path("alice//project"));
        assert!(!is_valid_project_path("/alice/project"));
        assert!(!is_valid_project_path("alice/project/"));
        assert!(!is_valid_project_path("alice/.repo"));
    }

    #[test]
    fn subproject_paths() {
        assert_eq!(
            split_subproject_path("nea/shelter+wiki"),
            Some(("nea/shelter", "wiki"))
        );
        assert_eq!(split_subproject_path("nea/shelter"), None);
        assert_eq!(
            SubprojectKind::from_slug("wiki"),
            Some(SubprojectKind::Wiki)
        );
        // Valid in a path, but no kind.
        assert!(is_valid_project_path("nea/shelter+docs"));
        assert_eq!(SubprojectKind::from_slug("docs"), None);
        assert_eq!(SubprojectKind::from_slug("Wiki"), None);
    }

    #[test]
    fn project_urls() {
        assert_eq!(
            project_api_url("https://host/prefix", "alice/project", ""),
            "https://host/prefix/api/shelter/v1/projects/alice/project"
        );
        assert_eq!(
            project_api_url("https://host/", "alice/project", "view"),
            "https://host/api/shelter/v1/projects/alice/project/view"
        );
        assert_eq!(
            project_api_url("http://h:8080", "a/b", "objects/tree/00"),
            "http://h:8080/api/shelter/v1/projects/a/b/objects/tree/00"
        );
    }

    #[test]
    fn ref_names() {
        let longest = format!("{}/{}", "a".repeat(250), "a".repeat(4));
        let too_long = format!("{}/{}", "a".repeat(250), "a".repeat(5));
        let too_long_component = "a".repeat(251);
        let valid = [
            "main",
            "feature/x",
            "push-kxqzvlmn",
            "v1.2.3",
            "a/b/c",
            "user@host",
            "a@b{c}",
            "x-",
            "a.b",
            "lock",
            "a.lock.b",
            "naïve",
            "@a",
            "HEADS",
            "a/HEAD",
            longest.as_str(),
        ];
        for name in valid {
            assert!(is_valid_ref_name(name), "{name:?} should be valid");
        }
        let invalid = [
            "",
            "-rf",
            "a b",
            "a\nb",
            "a\tb",
            "a\u{7f}b",
            "a\u{a0}b",
            "a\u{2003}b",
            "/a",
            "a/",
            "a//b",
            ".a",
            "a/.b",
            "a.lock",
            "a/b.lock/c",
            "a..b",
            "a.",
            "a/b.",
            "@",
            "HEAD",
            "a@{b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[b",
            "a\\b",
            too_long.as_str(),
            too_long_component.as_str(),
        ];
        for name in invalid {
            assert!(!is_valid_ref_name(name), "{name:?} should be invalid");
        }
    }
}
