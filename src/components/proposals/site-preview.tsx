"use client";

import type { SitePreview } from "$/proposals/dto";
import { publishSite, showPreview } from "$/site_previews";
import { ClosingInputs, FailureReason } from "@/components/site-notes";
import { Button } from "@/components/ui/button";
import { shortId } from "@/lib/format";

import { useAction } from "./use-action";

/** The link to the hosted preview of a proposal, whose head is the commit `head`. */
export function PreviewLink({ preview, head }: { preview: SitePreview; head: string | null }) {
  const { online } = preview;
  if (!online) return null;
  return (
    <Button variant="secondary" size="sm" render={<a href={online.url} target="_blank" rel="noreferrer" />}>
      {online.commit_id === head ? "Preview" : <span>Preview of <code className="font-mono">{shortId(online.commit_id)}</code></span>}
    </Button>
  );
}

/** What keeps the commit `head` of proposal `#number` from having a preview, and for maintainers the way to allow it. */
export function PreviewNotice({ path, number, preview, head }: {
  path: string;
  number: number;
  preview: SitePreview;
  head: string | null;
}) {
  const { pending, error, run } = useAction();
  const { next } = preview;
  // The page may know of a push that the server has not checked yet.
  if (!next || next.commit_id !== head) return null;
  if (!next.waiting) {
    return (
      <div className="text-caption">
        <p className="font-semibold text-destructive">Preview failed</p>
        {next.reason !== null && <FailureReason text={next.reason} />}
      </div>
    );
  }
  const allowed = preview.can_maintain && (next.needs_approval || !next.hidden_inputs);
  const closed = !next.needs_approval || next.private_inputs.length > 0 || next.hidden_inputs;
  const allow = next.needs_approval
    ? () => showPreview(path, number, next.commit_id)
    : () => publishSite(path, next.deployment, next.private_inputs);
  return (
    <div className="flex flex-wrap items-center gap-2 text-caption">
      {next.needs_approval && <p>Preview waits for a maintainer</p>}
      {closed && <ClosingInputs named={next.private_inputs} hidden={next.hidden_inputs} />}
      {allowed && (
        <Button type="button" size="sm" variant="secondary" disabled={pending} onClick={() => void run(allow)}>
          {next.needs_approval ? "Show preview" : "Publish anyway"}
        </Button>
      )}
      {error && <p role="alert" className="text-destructive">{error}</p>}
    </div>
  );
}
