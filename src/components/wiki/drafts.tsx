"use client";

import * as React from "react";

import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { CopyButton } from "@/components/ui/copy-button";
import { type Draft, dropDraft, keepDraft, openEditor, useAnyDraft, useDrafts, useKeepsDrafts } from "@/lib/drafts";
import { wikiEditHref } from "@/lib/project-route";

/** Whose drafts the page may show; `null` for a visitor without an account. */
export const ViewerContext = React.createContext<string | null>(null);

export function useViewerId(): string {
  const id = React.useContext(ViewerContext);
  if (id === null) throw new Error("drafts render inside an AccountProvider");
  return id;
}

/** How long the editor waits after a keystroke before it keeps the text, in milliseconds. */
const KEEP_DELAY = 400;

/**
 * Keeps `draft`, the unsaved edit `key` of the editor `at`, while it changes and when the page goes
 * away; `null` once there is nothing unsaved. `kept` is whether the browser takes it, which it
 * doesn't after a sign-out, and `giveUp` deletes it before the user leaves the page.
 */
export function useKeptDraft(key: string, at: Pick<Draft, "path" | "version" | "page">, draft: Draft | null): { kept: boolean; giveUp: () => void } {
  const [taken, setTaken] = React.useState(true);
  const keeps = useKeepsDrafts();
  const latest = React.useRef<Draft | null>(null);
  const givenUp = React.useRef(false);
  React.useLayoutEffect(() => {
    latest.current = draft;
  });
  const { path, version, page } = at;
  React.useLayoutEffect(() => openEditor(key, { path, version, page }), [key, path, version, page]);

  const { base, text, message } = draft ?? {};
  React.useEffect(() => {
    givenUp.current = false;
    if (draft === null) {
      dropDraft(key);
      return;
    }
    const timer = window.setTimeout(() => setTaken(keepDraft(draft)), KEEP_DELAY);
    return () => window.clearTimeout(timer);
  }, [key, base, text, message, keeps]);

  React.useEffect(() => {
    const flush = () => {
      if (latest.current !== null && !givenUp.current) keepDraft(latest.current);
    };
    const onVisibility = () => {
      if (document.visibilityState === "hidden") flush();
    };
    window.addEventListener("pagehide", flush);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.removeEventListener("pagehide", flush);
      document.removeEventListener("visibilitychange", onVisibility);
      // The page went away without asking, such as for a session that ended.
      flush();
    };
  }, []);

  return {
    kept: taken && keeps,
    giveUp: () => {
      givenUp.current = true;
      dropDraft(key);
    },
  };
}

/** Offers the draft `draft` of the page in the editor. Without `onContinue`, the page can't be edited. */
export function DraftOffer({ draft, moved, onContinue }: { draft: Draft; moved: boolean; onContinue: (() => void) | null }) {
  return (
    <Alert tone="accent" className="max-w-4xl">
      <AlertTitle>There is unsaved text of this page</AlertTitle>
      <AlertDescription>
        <p>
          You wrote it <Time value={new Date(draft.at).toISOString()} />, and it wasn’t saved.
          {moved && " The page has changed since. If you continue, you can compare both."}
        </p>
      </AlertDescription>
      <DraftActions draft={draft}>
        {onContinue !== null && (
          <Button size="sm" onClick={onContinue}>
            Continue with it
          </Button>
        )}
      </DraftActions>
    </Alert>
  );
}

/** What a user can do with a draft: `children`, copy its text, or discard it. */
function DraftActions({ draft, children }: { draft: Draft; children: React.ReactNode }) {
  return (
    <div className="col-start-1 mt-2 flex flex-wrap gap-2">
      {children}
      <CopyButton value={draft.text} variant="secondary" size="sm" copiedLabel="Copied the text">
        Copy the text
      </CopyButton>
      <Button variant="ghost" size="sm" onClick={() => dropDraft(draft.key)}>
        Discard it
      </Button>
    </div>
  );
}

/**
 * Says on every page but its editor that the tab has unsaved text of the viewer. So the text is
 * found again after a sign-in, which leads elsewhere, and when its project can't be read any more.
 */
export function DraftNotice() {
  // Without an account, nobody's drafts may be shown, or deleted as another user's.
  const viewer = React.useContext(ViewerContext);
  return viewer === null ? null : <ViewerDraftNotice viewer={viewer} />;
}

function ViewerDraftNotice({ viewer }: { viewer: string }) {
  const [draft, ...more] = useDrafts(viewer, null);
  if (draft === undefined) return null;
  return (
    <Alert tone="accent">
      <AlertTitle>You have unsaved text</AlertTitle>
      <AlertDescription>
        <p className="wrap-anywhere">
          Your edit of <span className="font-semibold">{draft.title}</span> in the wiki of{" "}
          <span className="font-mono">{draft.path}</span> isn’t saved.
          {more.length > 0 && ` There ${more.length === 1 ? "is 1 more" : `are ${more.length} more`}.`}
        </p>
      </AlertDescription>
      <DraftActions draft={draft}>
        <Button size="sm" render={<a href={wikiEditHref(draft.path, draft.version, draft.page)} />}>
          Open its editor
        </Button>
      </DraftActions>
    </Alert>
  );
}

/** Says at the sign-in that the tab has unsaved text, but not of whom or what. */
export function KeptDraftNote() {
  if (!useAnyDraft()) return null;
  return (
    <Alert tone="accent">
      <AlertTitle>Your unsaved text is still here</AlertTitle>
      <AlertDescription>Sign in again to go on with it.</AlertDescription>
    </Alert>
  );
}
