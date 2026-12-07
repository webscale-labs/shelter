import type { FlakeLock, LockNode, LockRef, NixAttr, NixInput, NixOutputs, NixValue } from "$/flake";
import { type FlakeView, flakeInfo, resolveRevision } from "$/reads";
import { CommitLine } from "@/components/project-files";
import { FlakeEvaluationPanel } from "@/components/project-flake-evaluation";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Card } from "@/components/ui/card";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";

/**
 * The Flake section: `/{owner}/{project}/flake[/{rev}]`, what `flake.nix` and `flake.lock` in the root
 * directory of the revision `rev` (the default bookmark when absent) say, read without evaluating
 * anything: the description, the inputs with their locked revisions, `nixConfig`, and the names
 * of the `outputs` function's arguments. The evaluated outputs of the exact commit come last, from
 * an offline sandbox, rendered by their own panel so that they never hold up the static read.
 */
export async function ProjectFlake({ path, rev }: { path: string; rev: string | null }) {
  let view: FlakeView | null;
  try {
    view = await flakeInfo(path, rev);
  } catch (error) {
    return (
      <Empty className="border border-dashed border-border bg-card">
        <EmptyHeader>
          <EmptyTitle>Nothing to show here</EmptyTitle>
          <EmptyDescription>{error instanceof Error ? error.message : String(error)}</EmptyDescription>
        </EmptyHeader>
      </Empty>
    );
  }
  if (view === null) {
    // A trunk push that removes flake.nix still has an output diff.
    const commit = await resolveRevision(path, rev || "trunk()").catch(() => null);
    return (
      <div className="flex min-w-0 flex-col gap-3">
        <Empty className="border border-dashed border-border bg-card">
          <EmptyHeader>
            <EmptyTitle>No flake</EmptyTitle>
            <EmptyDescription>
              {rev === null ? "The default bookmark" : <span className="font-mono">{rev}</span>} has no flake.nix or
              flake.lock in its root directory.
            </EmptyDescription>
          </EmptyHeader>
        </Empty>
        {commit && <FlakeEvaluationPanel key={commit.commit.commitId} path={path} commit={commit.commit.commitId} evaluate={false} descriptionKnown={false} />}
      </div>
    );
  }
  const nix = view.nix;
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <Badge tone="neutral" size="sm">
          <span className="font-mono">{view.rev}</span>
        </Badge>
        <span className="text-caption text-muted-foreground">
          Read from flake.nix and flake.lock without evaluating them.
        </span>
      </div>
      <CommitLine commit={view.commit} />
      {view.problems.length > 0 && (
        <Alert tone="warning">
          <AlertTitle>{view.problems.length === 1 ? "A problem" : "Some problems"} reading the flake</AlertTitle>
          <AlertDescription>
            <ul className="flex flex-col gap-1">
              {view.problems.map((problem, index) => (
                <li key={index}>{problem}</li>
              ))}
            </ul>
          </AlertDescription>
        </Alert>
      )}
      {nix?.notAttrset && (
        <Alert tone="neutral">
          <AlertTitle>flake.nix is computed</AlertTitle>
          <AlertDescription>
            It is {nix.notAttrset}, not an attribute set, so its description, inputs and settings are only known by
            evaluating it.
          </AlertDescription>
        </Alert>
      )}
      {nix?.description && (
        <Card size="sm" className="px-4 py-3 text-label">
          {nix.description.string !== null ? nix.description.string : <Value value={nix.description} />}
        </Card>
      )}
      <Inputs inputs={nix?.inputs ?? []} lock={view.lock} />
      {nix && nix.nixConfig.length > 0 && <Attrs title="nixConfig" attrs={nix.nixConfig} />}
      {nix?.outputs && <Outputs outputs={nix.outputs} />}
      {nix && nix.attrs.length > 0 && <Attrs title="Other attributes" attrs={nix.attrs} />}
      <FlakeEvaluationPanel
        key={view.commit.commitId}
        path={path}
        commit={view.commit.commitId}
        evaluate={nix !== null}
        descriptionKnown={nix?.description?.string != null}
      />
    </div>
  );
}

/** A heading above a section of the page. */
function SectionTitle({ children }: { children: React.ReactNode }) {
  return <h2 className="mt-2 text-label font-bold text-foreground">{children}</h2>;
}

/**
 * The flake's inputs: those flake.nix declares, in its order, then those only flake.lock has. Each
 * joins the root node's input of the same name in the lock file, followed to the node it resolves
 * to.
 */
function Inputs({ inputs, lock }: { inputs: NixInput[]; lock: FlakeLock | null }) {
  const nodes = new Map(lock?.nodes.map((node) => [node.key, node]));
  const lockInputs = (lock && nodes.get(lock.root)?.inputs) ?? [];
  const names = inputs.map((input) => input.name);
  for (const input of lockInputs) if (!names.includes(input.name)) names.push(input.name);
  if (names.length === 0) return null;
  return (
    <>
      <SectionTitle>Inputs</SectionTitle>
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Input</TableHead>
            <TableHead>Locked</TableHead>
            <TableHead>Follows</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {names.map((name) => {
            const declared = inputs.find((input) => input.name === name);
            const locked = lockInputs.find((input) => input.name === name);
            const target = locked?.target == null ? undefined : nodes.get(locked.target);
            const node = locked?.node != null ? target : undefined;
            const followed = locked?.follows != null ? target : undefined;
            return (
              <TableRow key={name}>
                <TableCell className="align-top whitespace-normal">
                  <span className="flex flex-wrap items-center gap-x-2 gap-y-1 font-mono">
                    {name}
                    {(declared?.flake?.boolean === false || node?.flake === false) && (
                      <Badge tone="outline" size="sm" title="flake = false: its source is used as it is">
                        not a flake
                      </Badge>
                    )}
                    {declared?.flake && declared.flake.boolean === null && (
                      <span className="text-caption text-muted-foreground">
                        flake = <Value value={declared.flake} />
                      </span>
                    )}
                  </span>
                  <span className="mt-1 block text-caption text-muted-foreground [overflow-wrap:anywhere]">
                    <Source declared={declared} node={node} />
                  </span>
                </TableCell>
                <TableCell className="align-top">
                  {node?.locked ? <Locked locked={node.locked} /> : <span className="text-muted-foreground">—</span>}
                </TableCell>
                <TableCell className="align-top whitespace-normal">
                  <Follows declared={declared} follows={locked?.follows ?? null} followed={followed} />
                </TableCell>
              </TableRow>
            );
          })}
        </TableBody>
      </Table>
    </>
  );
}

/**
 * Where an input comes from: flake.nix's `url` (unquoted when literal) or attributes, else the
 * lock file's `original`.
 */
function Source({ declared, node }: { declared: NixInput | undefined; node: LockNode | undefined }) {
  if (declared?.url?.string != null) return <span className="font-mono">{declared.url.string}</span>;
  if (declared?.url) return <Value value={declared.url} />;
  if (declared?.value) return <Value value={declared.value} />;
  const attrs = declared?.attrs ?? [];
  if (attrs.length > 0) {
    return (
      <span className="flex flex-wrap gap-x-3 gap-y-1">
        {attrs.map((attr) => (
          <span key={attr.name}>
            <span className="text-muted-foreground">{attr.name} = </span>
            <Value value={attr.value} />
          </span>
        ))}
      </span>
    );
  }
  if (node?.original) return <span className="font-mono">{refLabel(node.original)}</span>;
  return <span className="text-muted-foreground">—</span>;
}

/** A flake reference as a URL-like label: `github:owner/repo/ref`, the `url`, or `path:…`. */
export function refLabel(ref: LockRef): string {
  const attr = (name: string) => ref.attrs.find((item) => item.name === name)?.value ?? "";
  const suffix = ref.refName ? `/${ref.refName}` : "";
  switch (ref.kind) {
    case "github":
    case "gitlab":
    case "sourcehut":
      return `${ref.kind}:${ref.owner}/${ref.repo}${suffix}`;
    case "indirect":
      return `${attr("id")}${suffix}`;
    case "path":
      return `path:${attr("path")}`;
    default:
      return ref.url ?? ref.kind ?? "";
  }
}

/** The date of `lastModified` (seconds since the Unix epoch), unless it is negative or past what a `Date` holds. */
function modifiedDate(lastModified: number | null): Date | null {
  if (lastModified === null || lastModified < 0) return null;
  const date = new Date(lastModified * 1000);
  return Number.isNaN(date.getTime()) ? null : date;
}

/** The locked revision, short, with the date of its last modification. */
function Locked({ locked }: { locked: LockRef }) {
  const rev = locked.rev?.slice(0, 12);
  const date = modifiedDate(locked.lastModified);
  const revText =
    rev && locked.kind === "github" && locked.owner && locked.repo ? (
      <a
        href={`https://github.com/${locked.owner}/${locked.repo}/commit/${locked.rev}`}
        className="font-mono text-accent"
        title={locked.rev ?? undefined}
      >
        {rev}
      </a>
    ) : rev ? (
      <span className="font-mono" title={locked.rev ?? undefined}>
        {rev}
      </span>
    ) : (
      <span className="font-mono text-muted-foreground" title={locked.narHash ?? undefined}>
        {locked.narHash?.slice(0, 19) ?? "—"}
      </span>
    );
  return (
    <span className="flex flex-col">
      {revText}
      {date && (
        <time
          dateTime={date.toISOString()}
          className="text-caption text-muted-foreground"
          suppressHydrationWarning
        >
          {date.toLocaleDateString()}
        </time>
      )}
    </span>
  );
}

/**
 * What an input follows (flake.nix's `follows`, else the lock file's path) and the inputs of the
 * input that flake.nix makes follow others.
 */
function Follows({
  declared,
  follows,
  followed,
}: {
  declared: NixInput | undefined;
  follows: string[] | null;
  followed: LockNode | undefined;
}) {
  const own = declared?.follows ? (
    <Value value={declared.follows} />
  ) : follows !== null ? (
    <span className="font-mono">{follows.length === 0 ? "(this flake)" : follows.join("/")}</span>
  ) : null;
  const nested = declared?.inputs ?? [];
  if (own === null && nested.length === 0) return <span className="text-muted-foreground">—</span>;
  return (
    <span className="flex flex-col gap-1">
      {own && (
        <span>
          {own}
          {followed?.locked && (
            <span className="ms-2 text-caption text-muted-foreground">
              locked as {followed.locked.rev?.slice(0, 12) ?? refLabel(followed.locked)}
            </span>
          )}
        </span>
      )}
      {nested.map((input) => (
        <span key={input.name} className="text-caption">
          <span className="font-mono text-muted-foreground">inputs.{input.name} → </span>
          <Value value={input.follows} />
        </span>
      ))}
    </span>
  );
}

/** A value of flake.nix: a literal as it reads, or a computed one as a badge with its source. */
function Value({ value }: { value: NixValue }) {
  if (value.string !== null) return <span className="font-mono break-all">{JSON.stringify(value.string)}</span>;
  if (value.boolean !== null) return <span className="font-mono">{String(value.boolean)}</span>;
  if (value.integer !== null) return <span className="font-mono">{value.integer}</span>;
  if (value.strings !== null) {
    return <span className="font-mono break-all">[ {value.strings.map((item) => JSON.stringify(item)).join(" ")} ]</span>;
  }
  const source = value.dynamic ?? "";
  return (
    <span className="inline-flex max-w-full items-center gap-2" title={source}>
      <Badge tone="warning" size="sm">
        dynamic
      </Badge>
      <code className="truncate font-mono text-caption text-muted-foreground">{source}</code>
    </span>
  );
}

/** Attributes with dotted names and their values. */
function Attrs({ title, attrs }: { title: string; attrs: NixAttr[] }) {
  return (
    <>
      <SectionTitle>{title}</SectionTitle>
      <Table>
        <TableBody>
          {attrs.map((attr) => (
            <TableRow key={attr.name}>
              <TableCell className="w-0 align-top font-mono">{attr.name}</TableCell>
              <TableCell className="align-top whitespace-normal">
                <Value value={attr.value} />
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </>
  );
}

/** The `outputs` function's arguments, as its pattern reads. */
function Outputs({ outputs }: { outputs: NixOutputs }) {
  let body: React.ReactNode;
  if (outputs.dynamic !== null) {
    body = <Value value={{ string: null, boolean: null, integer: null, strings: null, dynamic: outputs.dynamic }} />;
  } else {
    const names = [...outputs.args, ...(outputs.ellipsis ? ["..."] : [])];
    const pattern = names.length > 0 || outputs.binding === null ? `{ ${names.join(", ")} }` : null;
    const signature =
      pattern === null ? outputs.binding : outputs.binding === null ? pattern : `${pattern}@${outputs.binding}`;
    body = <code className="font-mono">outputs = {signature}: …</code>;
  }
  return (
    <>
      <SectionTitle>Outputs</SectionTitle>
      <Card size="sm" className="px-4 py-3 text-label">
        {body}
      </Card>
    </>
  );
}
