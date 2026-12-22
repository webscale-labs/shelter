"use client";

import * as React from "react";
import { TreatServerError, navigate, refresh } from "@treatjs/client";
import { toast } from "sonner";
import { type WikiLink, wikiLinks } from "$/wiki";
import {
  type OwnProposal,
  type PageSource,
  type SaveTo,
  type WikiEditor as EditorView,
  saveWikiPage,
  wikiSource,
} from "$/wiki_edit";

import { EmptyState } from "@/components/empty-state";
import { LeaveGuard } from "@/components/leave-guard";
import { type Failed, Problem, errorMessage } from "@/components/problem";
import { cloneCommand, useProjectAddress } from "@/components/shell/clone";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { CopyButton } from "@/components/ui/copy-button";
import { Field, FieldDescription, FieldError, FieldLabel } from "@/components/ui/field";
import { MarkdownEditor } from "@/components/ui/markdown-editor";
import { RadioGroup, RadioGroupCard } from "@/components/ui/radio-group";
import { SingleToggleGroup } from "@/components/ui/single-toggle-group";
import { Snippet } from "@/components/ui/snippet";
import { Textarea } from "@/components/ui/textarea";
import { commitAuthor, shortId } from "@/lib/format";
import { readMarkdown } from "@/lib/markdown";
import { changeHref, proposalHref, wikiEditHref, wikiHref } from "@/lib/project-route";
import { cn } from "@/lib/utils";

import { WikiDocument, linkTargets, pageTitle } from "./wiki-document";
import { WIKI_PAGE_ID, WikiArrival } from "./wiki-frame";

const DiffView = React.lazy(() => import("@/components/ui/diff-view").then((module) => ({ default: module.DiffView })));

/** The version of the page that an edit started from, or that its author has seen since. */
type Base = {
  bookmark: string;
  /** The proposal that has this version; `null` for the bookmark's. */
  proposal: number | null;
  source: PageSource;
};

/** Another version of the page than the one the edit is based on. */
type Conflict = { message: string; proposal: number | null };

type Failure = { title: string; message: string };

const mono = "font-mono wrap-anywhere";

/**
 * The editor of one page of a wiki. `view` is what the server says of the page now, and `asked` its
 * address in the URL. The first `view` that can be edited fills the editor. A later one, after a
 * refresh, only changes what the editor offers: the text stays until it is saved or given up.
 */
export function WikiEditor({ path, version, asked, view }: { path: string; version: string; asked: string; view: EditorView | Failed }) {
  const [base, setBase] = React.useState(() => baseOf(view));
  const [text, setText] = React.useState(base?.source.text ?? "");
  const [message, setMessage] = React.useState("");
  const [saved, setSaved] = React.useState(false);
  const latest = baseOf(view);
  const dirty = base !== null && !saved && (text !== (base.source.text ?? "") || message.trim() !== "");

  // Without an edit, the editor shows what the page is now.
  if (latest !== null && !dirty && !saved && base?.source.commitId !== latest.source.commitId) {
    setBase(latest);
    setText(latest.source.text ?? "");
  }

  const page = "failed" in view ? asked : view.page;
  const name = pageTitle(page);
  const added = base !== null && base.source.text === null;
  const heading = added ? `New page: ${name}` : `Edit ${name}`;
  return (
    <article id={WIKI_PAGE_ID} aria-label={heading} className="flex min-w-0 flex-col gap-4 outline-none">
      <WikiArrival view={JSON.stringify(["edit", version, asked])} current={page} />
      <LeaveGuard when={dirty} title="Leave without saving?">
        Your edit of <span className="font-semibold">{name}</span> isn’t saved. It is lost if you leave this page.
      </LeaveGuard>
      <header className="flex min-w-0 flex-col gap-1">
        <h1 className="wrap-anywhere font-display text-lead text-foreground">{heading}</h1>
        {base !== null && (
          <p className="text-label text-muted-foreground">
            <span className={cn(mono, "text-foreground")}>{base.source.file}</span> on{" "}
            <Where view={view} bookmark={base.bookmark} />
          </p>
        )}
      </header>
      {base === null ? (
        <NotEditable path={path} version={version} asked={asked} view={view} />
      ) : !("failed" in view) && !view.webCommits ? (
        <EditCommands view={view} base={base} text={dirty ? text : null} />
      ) : (
        <Editing
          path={path}
          version={version}
          page={page}
          view={view}
          base={base}
          setBase={setBase}
          text={text}
          setText={setText}
          message={message}
          setMessage={setMessage}
          onSaved={() => setSaved(true)}
        />
      )}
    </article>
  );
}

function baseOf(view: EditorView | Failed): Base | null {
  if ("failed" in view || view.source === null || view.version.bookmark === null) return null;
  return { bookmark: view.version.bookmark, proposal: null, source: view.source };
}

/** Which version the bookmark is for readers. */
function Where({ view, bookmark }: { view: EditorView | Failed; bookmark: string }) {
  const name = <span className={mono}>{bookmark}</span>;
  if ("failed" in view || view.version.bookmark !== bookmark) return name;
  if (view.version.release === null) return <>{name}, the wiki’s trunk</>;
  return (
    <>
      {name}, the docs of release <span className={mono}>{view.version.release.tag}</span>
    </>
  );
}

/** Why the page has no editor, and where to go instead. */
function NotEditable({ path, version, asked, view }: { path: string; version: string; asked: string; view: EditorView | Failed }) {
  if ("failed" in view) return <Problem message={view.failed} />;
  const back = (
    <Button variant="secondary" render={<a href={wikiHref(path, version, asked)} />}>
      Back to the wiki
    </Button>
  );
  if (view.refusal !== null) {
    return (
      <EmptyState title="This page can’t be edited here" action={back}>
        {sentence(view.refusal)}
      </EmptyState>
    );
  }
  if (view.version.commit !== null) {
    return (
      <EmptyState
        title="This version never changes"
        action={
          <div className="flex flex-wrap justify-center gap-2">
            <Button render={<a href={wikiEditHref(path, "trunk", asked)} />}>Edit it on trunk</Button>
            {back}
          </div>
        }
      >
        <span className={mono}>{view.version.requested}</span> shows one fixed change of the wiki. You can edit the page on trunk
        instead, for the releases to come.
      </EmptyState>
    );
  }
  return (
    <EmptyState title="This version has no pages to edit" action={back}>
      The wiki says why.
    </EmptyState>
  );
}

/** How to edit the page in a clone, for a project that needs the signature of a user on each change. */
function EditCommands({ view, base, text }: { view: EditorView; base: Base; text: string | null }) {
  const address = useProjectAddress(view.path);
  const { file } = base.source;
  const added = base.source.text === null;
  const folder = (view.path.split("/").at(-1) ?? view.path).replace("+", "-");
  // An editor doesn't make the folder of a new file.
  const directory = added && file.includes("/") ? file.slice(0, file.lastIndexOf("/")) : null;
  const other = view.version.kind === "trunk" ? null : base.bookmark;
  return (
    <div className="flex max-w-3xl flex-col gap-4">
      {text !== null && (
        <Alert tone="warning">
          <AlertTitle>Your edit isn’t saved</AlertTitle>
          <AlertDescription className="flex flex-col items-start gap-2">
            <p>The project takes only changes that you sign yourself now. Copy your text, and commit it in a clone.</p>
            <CopyButton value={text} variant="secondary" size="sm" copiedLabel="Copied your text">
              Copy your text
            </CopyButton>
          </AlertDescription>
        </Alert>
      )}
      <p className="text-body">
        This project needs your own signature on each change, which a web page can’t make. {added ? "Add" : "Edit"} the page in a clone
        of the wiki instead:
      </p>
      {address !== null && (
        <Snippet
          prompt
          lines={[
            cloneCommand(address),
            `cd ${folder}`,
            ...(other === null ? [] : [`shl new ${shellWord(`${other}@origin`)}`]),
            ...(directory === null ? [] : [`mkdir -p ${shellWord(directory)}`]),
            `$EDITOR ${shellWord(file)}`,
            `shl commit -m ${shellWord(`${added ? "Add" : "Edit"} ${file}`)}`,
            other === null ? "shl pr" : `shl pr --to ${shellWord(other)}`,
          ]}
        />
      )}
      <p className="text-label text-muted-foreground">
        <span className="font-mono">shl pr</span> opens a proposal. jj has to sign your commits with a key that is in your account
        settings.
      </p>
    </div>
  );
}

type EditingProps = {
  path: string;
  version: string;
  page: string;
  view: EditorView | Failed;
  base: Base;
  setBase: (base: Base) => void;
  text: string;
  setText: (text: string) => void;
  message: string;
  setMessage: (message: string) => void;
  onSaved: () => void;
};

function Editing({ path, version, page, view, base, setBase, text, setText, message, setMessage, onSaved }: EditingProps) {
  const id = React.useId();
  const [key] = React.useState(newKey);
  const [way, setWay] = React.useState<SaveTo>({ type: "propose" });
  const [pending, setPending] = React.useState<"save" | "theirs" | null>(null);
  const [problem, setProblem] = React.useState<Failure | null>(null);
  const [refused, setRefused] = React.useState<Conflict | null>(null);
  const [theirs, setTheirs] = React.useState<{ before: PageSource; now: Base } | null>(null);
  const lock = React.useRef(false);
  const { source, bookmark } = base;
  const added = source.text === null;
  const editor = "failed" in view ? null : view;
  const proposals = editor?.proposals ?? [];
  const mayCommit = editor?.mayCommit ?? false;

  // What the server no longer offers can't stay picked.
  const to: SaveTo =
    (way.type === "commit" && !mayCommit) ||
    (way.type === "proposal" && !proposals.some((proposal) => proposal.number === way.value))
      ? { type: "propose" }
      : way;

  // A refresh can tell of another version before the server has to refuse this one.
  const latest = baseOf(view);
  const moved =
    latest !== null &&
    base.proposal === null &&
    latest.bookmark === bookmark &&
    latest.source.file === source.file &&
    latest.source.text !== source.text;
  const conflict: Conflict | null =
    refused ??
    (moved ? { message: `${JSON.stringify(source.file)} changed on ${bookmark} since you opened it`, proposal: null } : null);

  /** Runs `work` unless other work runs, and says why it failed. */
  async function run(kind: "save" | "theirs", work: () => Promise<void>, failed: (error: unknown) => void) {
    if (lock.current) return;
    lock.current = true;
    setPending(kind);
    setProblem(null);
    try {
      await work();
    } catch (error) {
      failed(error);
    } finally {
      lock.current = false;
      setPending(null);
    }
  }

  function save(to: SaveTo) {
    if (added && text.trim() === "") {
      setProblem({ title: "The page is empty", message: "Write something before you save it." });
      return;
    }
    void run(
      "save",
      async () => {
        const edit = { path, bookmark, file: source.file, commitId: source.commitId, text, message, key };
        const { proposal } = await saveWikiPage(edit, to);
        onSaved();
        toast.success(
          proposal === null
            ? `Committed to ${bookmark}`
            : to.type === "propose"
              ? `Opened proposal #${proposal}`
              : `Added to proposal #${proposal}`,
        );
        await navigate(proposal === null ? wikiHref(path, version, page) : proposalHref(path, proposal));
      },
      (error) => {
        const code = error instanceof TreatServerError ? error.code : null;
        const message = errorMessage(error);
        if (code === "stale-state") {
          setRefused({ message, proposal: to.type === "proposal" ? to.value : null });
        } else if (code === "no-changes") {
          setProblem({ title: "There is nothing to save", message });
        } else if (code === null) {
          setProblem({ title: "The server didn’t answer", message: "Your text is still here. Saving again never saves it twice." });
        } else {
          setProblem({ title: "Your edit isn’t saved", message });
        }
        // The offered ways may have changed: a proposal merged, or the project takes no web edits.
        // Without an answer, the server is out of reach, and a refresh would load the page anew,
        // without the text.
        if (code !== null) void refresh().catch(() => {});
      },
    );
  }

  /** Shows the other version beside the text. Its author has seen it then, so saving may replace it. */
  function show({ proposal }: Conflict) {
    void run(
      "theirs",
      async () => {
        const now: Base = { bookmark, proposal, source: await wikiSource(path, bookmark, proposal, source.file) };
        setTheirs({ before: source, now });
        setBase(now);
        setRefused(null);
      },
      (error) => setProblem({ title: "The other version can’t be shown", message: errorMessage(error) }),
    );
  }

  return (
    <form
      className="flex min-w-0 flex-col gap-5"
      onSubmit={(event) => {
        event.preventDefault();
        save(to);
      }}
    >
      {"failed" in view && (
        <Alert tone="danger">
          <AlertTitle>The page can’t be read any more</AlertTitle>
          <AlertDescription>{sentence(view.failed)} Your text is still here.</AlertDescription>
        </Alert>
      )}
      <Panes
        yours={
          <PageText id={`${id}-text`} path={path} wikiPath={editor?.path ?? null} version={version} page={page} base={base} text={text} setText={setText} />
        }
        theirs={theirs && <Theirs wikiPath={editor?.path ?? null} {...theirs} onHide={() => setTheirs(null)} />}
      />
      <div className="flex max-w-4xl min-w-0 flex-col gap-4">
        {conflict !== null && (
          <Alert tone="warning">
            <AlertTitle>The page changed while you were editing</AlertTitle>
            <AlertDescription className="flex flex-col items-start gap-2">
              <p>{sentence(conflict.message)} Nothing is lost: your text is still here, and so is the other version.</p>
              <div className="flex flex-wrap gap-2">
                <Button size="sm" variant="secondary" disabled={pending !== null} status={pending === "theirs" ? "loading" : undefined} onClick={() => show(conflict)}>
                  Show their version beside mine
                </Button>
                {to.type === "commit" && (
                  <Button size="sm" variant="ghost" disabled={pending !== null} onClick={() => save({ type: "propose" })}>
                    Propose mine instead
                  </Button>
                )}
              </div>
            </AlertDescription>
          </Alert>
        )}
        <Field>
          <FieldLabel htmlFor={`${id}-message`}>What did you change?</FieldLabel>
          <Textarea
            id={`${id}-message`}
            value={message}
            onChange={(event) => setMessage(event.target.value)}
            rows={1}
            placeholder={`${added ? "Add" : "Edit"} ${source.file}`}
            aria-describedby={`${id}-message-hint`}
          />
          <FieldDescription id={`${id}-message-hint`}>
            {to.type === "propose" ? "The first line is the title of the proposal." : "The description of the change."}
          </FieldDescription>
        </Field>
        <Ways bookmark={bookmark} mayCommit={mayCommit} proposals={proposals} to={to} onPick={setWay} />
        <FieldError>
          {problem && (
            <>
              <span className="font-semibold">{problem.title}.</span> {sentence(problem.message)}
            </>
          )}
        </FieldError>
        <div className="flex flex-wrap items-center gap-2">
          <Button type="submit" size="lg" disabled={pending !== null} status={pending === "save" ? "loading" : undefined}>
            {to.type === "commit" ? <>Commit to {bookmark}</> : to.type === "proposal" ? <>Add to #{to.value}</> : "Propose edit"}
          </Button>
          <Button variant="ghost" size="lg" render={<a href={wikiHref(path, version, page)} />}>
            Cancel
          </Button>
        </div>
      </div>
    </form>
  );
}

/** The ways to save the edit that the user has. With one way there is nothing to pick. */
function Ways({ bookmark, mayCommit, proposals, to, onPick }: {
  bookmark: string;
  mayCommit: boolean;
  proposals: OwnProposal[];
  to: SaveTo;
  onPick: (to: SaveTo) => void;
}) {
  const id = React.useId();
  const target = <span className={mono}>{bookmark}</span>;
  if (!mayCommit && proposals.length === 0) {
    return (
      <p className="text-label text-muted-foreground">
        This opens a proposal to {target}. Readers see your edit once a maintainer has merged it.
      </p>
    );
  }
  const [newest] = proposals;
  const picked = to.type === "proposal" ? to.value : newest?.number;
  const describe = (proposal: OwnProposal) => `#${proposal.number} · ${proposal.title}${proposal.draft ? " (draft)" : ""}`;
  return (
    <div className="flex min-w-0 flex-col gap-2">
      <span id={id} className="text-label font-bold">
        How do you want to save it?
      </span>
      <RadioGroup
        aria-labelledby={id}
        value={to.type}
        onValueChange={(type) => {
          if (type === "proposal") {
            if (newest !== undefined) onPick({ type, value: newest.number });
          } else {
            onPick({ type: type as "commit" | "propose" });
          }
        }}
        className="gap-2"
      >
        <RadioGroupCard value="propose" title="Propose it" description={<>Opens a proposal to {target} that others can review.</>} />
        {newest !== undefined && (
          <RadioGroupCard
            value="proposal"
            title={proposals.length === 1 ? `Add it to your proposal #${newest.number}` : "Add it to a proposal of yours"}
            description={
              <span className="wrap-anywhere">
                {proposals.length === 1 ? newest.title : "Keeps edits together that belong together."}
              </span>
            }
          />
        )}
        {mayCommit && (
          <RadioGroupCard value="commit" title={<>Commit it to {target}</>} description="Readers see it at once, without a review." />
        )}
      </RadioGroup>
      {to.type === "proposal" && proposals.length > 1 && (
        <select
          aria-label="Your proposal"
          value={picked}
          onChange={(event) => onPick({ type: "proposal", value: Number(event.target.value) })}
          className="h-9 w-full min-w-0 rounded-md border border-input bg-background px-2 text-label text-foreground focus-ring"
        >
          {proposals.map((proposal) => (
            <option key={proposal.number} value={proposal.number}>
              {describe(proposal)}
            </option>
          ))}
        </select>
      )}
    </div>
  );
}

/** The text of the page, with a preview that shows it as its readers will see it. */
function PageText({ id, path, wikiPath, version, page, base, text, setText }: {
  id: string;
  path: string;
  /** `null` while the page can't be read, when there is no preview. */
  wikiPath: string | null;
  version: string;
  page: string;
  base: Base;
  text: string;
  setText: (text: string) => void;
}) {
  const { commitId, file } = base.source;
  const renderPreview = React.useMemo(() => {
    if (wikiPath === null) return undefined;
    // The links of one commit lead to the same places for as long as the page is edited.
    const links = new Map<string, WikiLink>();
    return async (markdown: string) => {
      const document = readMarkdown(markdown);
      const targets = linkTargets(document).filter((target) => !links.has(target));
      if (targets.length > 0) {
        // Without an answer, the links show as text, and the next preview asks again.
        const found = await wikiLinks(path, commitId, file, targets).catch(() => []);
        found.forEach((link, index) => links.set(targets[index], link));
      }
      return (
        <WikiDocument path={path} wikiPath={wikiPath} version={version} commitId={commitId} page={page} document={document} links={links} />
      );
    };
  }, [path, wikiPath, version, commitId, file, page]);
  return (
    <MarkdownEditor
      id={id}
      variant="document"
      aria-label={`Text of ${file}`}
      value={text}
      onChange={setText}
      placeholder="Write the page in Markdown…"
      renderPreview={renderPreview}
      className="max-w-4xl data-[view=split]:max-w-none"
    />
  );
}

/** Two versions of the page beside each other, or on a narrow screen one at a time. */
function Panes({ yours, theirs }: { yours: React.ReactNode; theirs: React.ReactNode }) {
  const [shown, setShown] = React.useState<"yours" | "theirs">("theirs");
  const both = theirs !== null;
  return (
    <div className="flex min-w-0 flex-col gap-3">
      {both && (
        <SingleToggleGroup
          label="Shown version"
          options={[["yours", "Your text"], ["theirs", "Their version"]] as const}
          value={shown}
          onValueChange={setShown}
          className="lg:hidden"
        />
      )}
      <div className={cn("min-w-0", both && "grid gap-5 lg:grid-cols-2 lg:items-start")}>
        <div className={cn("min-w-0", both && shown === "theirs" && "max-lg:hidden")}>{yours}</div>
        {both && <div className={cn("min-w-0", shown === "yours" && "max-lg:hidden")}>{theirs}</div>}
      </div>
    </div>
  );
}

/** What others made of the page since `before`: their version, with their changes marked. */
function Theirs({ wikiPath, before, now, onHide }: { wikiPath: string | null; before: PageSource; now: Base; onHide: () => void }) {
  const { source, proposal, bookmark } = now;
  const change = source.lastChange;
  const heading = React.useRef<HTMLHeadingElement>(null);
  React.useEffect(() => heading.current?.focus(), [source.commitId]);
  return (
    <section aria-label="Their version" className="flex min-w-0 flex-col gap-2">
      <div className="flex min-h-8 flex-wrap items-center justify-between gap-2">
        <h2 ref={heading} tabIndex={-1} className="font-display text-tab outline-none">
          Their version
        </h2>
        <div className="flex items-center gap-1">
          {source.text !== null && (
            <CopyButton value={source.text} variant="ghost" size="sm">
              Copy
            </CopyButton>
          )}
          <Button variant="ghost" size="sm" onClick={onHide}>
            Hide
          </Button>
        </div>
      </div>
      <p className="text-caption text-muted-foreground">
        On {proposal === null ? <span className={mono}>{bookmark}</span> : `proposal #${proposal}`}
        {change !== null && wikiPath !== null && (
          <>
            , from{" "}
            <a href={changeHref(wikiPath, change.commitId)} target="_blank" className="font-mono underline underline-offset-4">
              {shortId(change.changeId)}
            </a>{" "}
            by {commitAuthor(change)}, <Time value={change.author.timestamp} />
          </>
        )}
        . Take over what you need. Saving then replaces it with your text.
      </p>
      {source.text === null ? (
        <p className="text-label">They deleted the page.</p>
      ) : (
        <React.Suspense fallback={<p role="status" className="text-label text-muted-foreground">Loading their changes…</p>}>
          <DiffView
            aria-label="Their changes"
            wrap
            files={[
              {
                path: source.file,
                status: before.text === null ? "added" : "modified",
                oldContents: before.text ?? "",
                newContents: source.text,
              },
            ]}
          />
        </React.Suspense>
      )}
    </section>
  );
}

/** A message of the server as a sentence. */
function sentence(message: string): string {
  const text = message.charAt(0).toUpperCase() + message.slice(1);
  return /[.!?]$/.test(text) ? text : `${text}.`;
}

/** `word` as one word of a shell command. */
function shellWord(word: string): string {
  return /^[\w@%+=:,./-]+$/.test(word) ? word : `'${word.replaceAll("'", "'\\''")}'`;
}

/** A random name for this edit, by which the server knows a second try. */
function newKey(): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join("");
}
