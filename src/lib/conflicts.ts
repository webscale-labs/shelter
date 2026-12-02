import type { ConflictFileView, ConflictTerm } from "$/reads";
import type { ConflictFile, Region, Term } from "@/components/ui/conflict-view";

function toTerm(view: ConflictTerm): Term {
  const term: Term = { label: view.label, lines: view.lines };
  if (view.changeId) term.changeId = view.changeId;
  if (view.commitId) term.commitId = view.commitId;
  if (view.description) term.description = view.description;
  return term;
}

/** A server conflict for `ConflictView`, which shows `fileConflict` and the regions as they are. */
export function toConflictFile(view: ConflictFileView): ConflictFile {
  return {
    path: view.path,
    fileConflict: view.kind,
    regions: view.regions.map(
      (region): Region =>
        region.kind === "resolved"
          ? { kind: "resolved", lines: region.lines }
          : { kind: "conflict", sides: region.sides.map(toTerm), bases: region.bases.map(toTerm) },
    ),
  };
}
