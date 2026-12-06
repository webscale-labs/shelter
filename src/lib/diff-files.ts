import type { DiffFile } from "$/reads";
import type { DiffFileData } from "@/components/ui/diff-view";
import { toConflictFile } from "@/lib/conflicts";

/**
 * A changed file of the reads API for `DiffView`. A patch too large to send, or a side too large
 * to read, shows as a file without hunks; a conflicted file with its conflict's regions renders
 * ConflictView instead of its patch.
 */
export function toDiffFile(file: DiffFile, changeId?: string): DiffFileData {
  return {
    path: file.path,
    status: file.binary ? "binary" : file.change,
    patch: file.patch ?? undefined,
    meta: file.patchTooLarge || file.tooLarge ? "Too large to show" : file.conflicted ? "Conflicted" : undefined,
    changeId,
    conflict: file.conflict ? toConflictFile(file.conflict) : undefined,
  };
}
