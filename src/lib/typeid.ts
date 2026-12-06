/**
 * Jetify TypeID v0.3.0 helpers mirroring `src/server/typeid.rs`.
 *
 * Entities with surrogate TypeID primary keys store canonical TypeID strings
 * (`<prefix>_<26-char base32>`) directly in SeaORM models and wire payloads.
 */

const ALPHABET = "0123456789abcdefghjkmnpqrstvwxyz";
const SUFFIX_LEN = 26;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export const TYPEID_PREFIX = {
  user: "user",
  project: "project",
  projectCollaborator: "project_collaborator",
  workItem: "work_item",
  issue: "issue",
  label: "label",
  proposal: "proposal",
  proposalReview: "proposal_review",
  proposalMergeGroup: "proposal_merge_group",
  proposalRevision: "proposal_revision",
  proposalEvent: "proposal_event",
  proposalDiffThread: "proposal_diff_thread",
  proposalDiffComment: "proposal_diff_comment",
  threadComment: "thread_comment",
  threadCommentRevision: "thread_comment_revision",
  issueType: "issue_type",
  serverInvite: "server_invite",
  signingKey: "signing_key",
  release: "release",
} as const;

const DECODE_TABLE = new Map<string, number>(
  Array.from(ALPHABET, (char, index) => [char, index]),
);

/** Formats a hyphenated UUID string as `<prefix>_<26-char base32>` (or bare suffix if prefix is empty). */
export function formatTypeId(prefix: string, uuid: string): string {
  if (!UUID_RE.test(uuid)) {
    throw new Error(`Invalid UUID: ${uuid}`);
  }
  const value = BigInt(`0x${uuid.replaceAll("-", "")}`);
  let suffix = "";
  for (let i = 0; i < SUFFIX_LEN; i += 1) {
    const shift = BigInt((SUFFIX_LEN - 1 - i) * 5);
    const digit = Number((value >> shift) & 0x1fn);
    const char = ALPHABET[digit];
    if (char === undefined) {
      throw new Error(`Invalid base32 digit: ${digit}`);
    }
    suffix += char;
  }
  return prefix === "" ? suffix : `${prefix}_${suffix}`;
}

/** Parses a TypeID string matching `expectedPrefix` and returns its lowercase hyphenated UUID string. */
export function parseTypeId(expectedPrefix: string, text: string): string {
  let suffix: string;
  if (expectedPrefix === "") {
    suffix = text;
  } else {
    const marker = `${expectedPrefix}_`;
    if (!text.startsWith(marker)) {
      throw new Error(`TypeID prefix mismatch: expected "${expectedPrefix}"`);
    }
    suffix = text.slice(marker.length);
  }
  if (suffix.length !== SUFFIX_LEN) {
    throw new Error(`TypeID suffix must be ${SUFFIX_LEN} characters, got ${suffix.length}`);
  }
  let value = 0n;
  for (let i = 0; i < SUFFIX_LEN; i += 1) {
    const char = suffix[i];
    if (char === undefined) {
      throw new Error("Missing TypeID character");
    }
    const digit = DECODE_TABLE.get(char);
    if (digit === undefined) {
      throw new Error(`Invalid TypeID base32 character: ${char}`);
    }
    if (i === 0 && digit > 7) {
      throw new Error("TypeID suffix overflows 128 bits");
    }
    value = (value << 5n) | BigInt(digit);
  }
  const hex = value.toString(16).padStart(32, "0");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}
