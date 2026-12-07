import type { FlakeLock, LockNode, LockRef, NixAttr, NixInput, NixOutputs, NixValue } from "$/flake";
import { type FlakeView, flakeInfo, resolveRevision } from "$/reads";
import { FlakeOutputs } from "@/components/project-flake-outputs";
import { FlakeBinaryCache, UseFlake } from "@/components/project-flake-use";
import { Age } from "@/components/project-overview";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Empty, EmptyDescription, EmptyHeader, EmptyTitle } from "@/components/ui/empty";
import { Table, TableBody, TableCell, TableRow } from "@/components/ui/table";
import { codeHref } from "@/lib/project-route";

/**
 * The Flake section: `/{owner}/{project}/flake[/{rev}]`, what `flake.nix` and `flake.lock` in the root
 * directory of the revision `rev` (the default bookmark when absent) say, read without evaluating
 * anything: the description, the inputs with their locked revisions, and the names of the
 * `outputs` function's arguments. The evaluated outputs of the exact commit fill the Outputs
 * table from an offline sandbox, in their own client component so that they never hold up the
 * static read.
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
        {commit && (
          <FlakeOutputs key={commit.commit.commitId} path={path} commit={commit.commit.commitId} evaluate={false} />
        )}
      </div>
    );
  }
  const nix = view.nix;
  const description = nix?.description?.string ?? null;
  const lockedAt = latestInputDate(view.lock);
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <header className="flex min-w-0 flex-wrap items-start gap-3">
        <div className="flex min-w-0 flex-1 flex-col gap-1.5">
          <h1 className="font-display text-lead text-foreground">flake.nix</h1>
          {description !== null && <p className="text-label text-foreground">{description}</p>}
          <p className="flex flex-wrap items-center gap-x-1.5 text-caption text-muted-foreground">
            <span>evaluated at</span>
            <span className="font-mono">{trunkLabel(view.rev)}</span>
            <span className="font-mono">{view.commit.changeId.slice(0, Math.max(7, view.commit.changePrefixLen))}</span>
            <span>·</span>
            <span className="font-mono">{view.commit.commitId.slice(0, 7)}</span>
            <span>·</span>
            <Age timestamp={view.commit.committer.timestamp} prefix="last changed" />
            {lockedAt !== null && (
              <>
                <span>·</span>
                <Age timestamp={lockedAt.toISOString()} prefix="inputs locked" />
              </>
            )}
          </p>
        </div>
        <div className="flex shrink-0 items-center gap-2">
          {view.lock !== null && (
            <Button variant="secondary" render={<a href={codeHref(path, view.rev, "flake.lock")} />}>
              flake.lock
            </Button>
          )}
          {nix !== null && (
            <Button variant="secondary" render={<a href={codeHref(path, view.rev, "flake.nix")} />}>
              View flake.nix
            </Button>
          )}
        </div>
      </header>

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

      <div className="flex min-w-0 flex-col gap-4 lg:flex-row lg:items-start">
        <div className="flex min-w-0 flex-1 flex-col gap-3.5">
          <UseFlake path={path} commit={view.commit.commitId} />
          <FlakeOutputs
            key={view.commit.commitId}
            path={path}
            commit={view.commit.commitId}
            evaluate={nix !== null}
          />
          {nix && (nix.nixConfig.length > 0 || nix.attrs.length > 0 || nix.outputs !== null) && (
            <details className="text-caption">
              <summary className="cursor-pointer text-muted-foreground">Everything else in flake.nix</summary>
              <div className="mt-2 flex flex-col gap-3">
                {nix.outputs !== null && <Outputs outputs={nix.outputs} />}
                {nix.nixConfig.length > 0 && <Attrs title="nixConfig" attrs={nix.nixConfig} />}
                {nix.attrs.length > 0 && <Attrs title="Other attributes" attrs={nix.attrs} />}
              </div>
            </details>
          )}
        </div>
        <aside className="flex min-w-0 w-full shrink-0 flex-col gap-2.5 lg:w-[300px]">
          <InputsCard inputs={nix?.inputs ?? []} lock={view.lock} />
          <FlakeBinaryCache path={path} />
        </aside>
      </div>
    </div>
  );
}

/** The revision as a short label: `trunk()` reads as `trunk`. */
function trunkLabel(rev: string): string {
  return rev === "trunk()" ? "trunk" : rev;
}

/** A heading above a section of the flake.nix details. */
function SectionTitle({ children }: { children: React.ReactNode }) {
  return <h2 className="text-label font-bold text-foreground">{children}</h2>;
}

/** The latest `lastModified` of the lock's nodes, as the time the inputs were locked. */
function latestInputDate(lock: FlakeLock | null): Date | null {
  let latest: number | null = null;
  for (const node of lock?.nodes ?? []) {
    const value = node.locked?.lastModified ?? null;
    if (value !== null && (latest === null || value > latest)) latest = value;
  }
  const date = latest === null ? null : modifiedDate(latest);
  return date;
}

/**
 * The flake's inputs, as the sidebar lists them: those flake.nix declares, in its order, then
 * those only flake.lock has. Each joins the root node's input of the same name in the lock file,
 * followed to the node it resolves to.
 */
function InputsCard({ inputs, lock }: { inputs: NixInput[]; lock: FlakeLock | null }) {
  const nodes = new Map(lock?.nodes.map((node) => [node.key, node]));
  const lockInputs = (lock && nodes.get(lock.root)?.inputs) ?? [];
  const names = inputs.map((input) => input.name);
  for (const input of lockInputs) if (!names.includes(input.name)) names.push(input.name);
  return (
    <Card className="min-w-0 gap-2">
      <h2 className="text-label font-bold text-foreground">Inputs</h2>
      {names.length === 0 ? (
        <p className="text-caption text-muted-foreground">The flake declares no inputs.</p>
      ) : (
        names.map((name) => {
          const declared = inputs.find((input) => input.name === name);
          const locked = lockInputs.find((input) => input.name === name);
          const target = locked?.target == null ? undefined : nodes.get(locked.target);
          const node = locked?.node != null ? target : undefined;
          const date = modifiedDate(node?.locked?.lastModified ?? null);
          return (
            <div key={name} className="flex min-w-0 items-center gap-1.5">
              <div className="flex min-w-0 flex-col gap-px text-caption leading-4">
                <span className="flex items-center gap-1.5 font-mono font-bold text-foreground">
                  {name}
                  {(declared?.flake?.boolean === false || node?.flake === false) && (
                    <Badge tone="outline" size="sm" title="flake = false: its source is used as it is">
                      not a flake
                    </Badge>
                  )}
                </span>
                <span className="truncate font-mono text-muted-foreground">
                  <Source declared={declared} node={node} />
                </span>
              </div>
              <div className="flex-1" />
              {date && (
                <span className="shrink-0 text-caption text-muted-foreground">
                  <Age timestamp={date.toISOString()} />
                </span>
              )}
            </div>
          );
        })
      )}
    </Card>
  );
}

/**
 * Where an input comes from: flake.nix's `url` (unquoted when literal) or attributes, else the
 * lock file's `original`.
 */
function Source({ declared, node }: { declared: NixInput | undefined; node: LockNode | undefined }) {
  if (declared?.url?.string != null) return <>{declared.url.string}</>;
  if (declared?.url) return <Value value={declared.url} />;
  if (declared?.value) return <Value value={declared.value} />;
  const attrs = declared?.attrs ?? [];
  if (attrs.length > 0) {
    return (
      <>
        {attrs.map((attr, index) => (
          <span key={attr.name}>
            {index > 0 && " "}
            {attr.name} = <Value value={attr.value} />
          </span>
        ))}
      </>
    );
  }
  if (node?.original) return <>{refLabel(node.original)}</>;
  return <>—</>;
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

/** A value of flake.nix: a literal as it reads, or a computed one as a badge with its source. */
function Value({ value }: { value: NixValue }) {
  if (value.string !== null) return <>{JSON.stringify(value.string)}</>;
  if (value.boolean !== null) return <>{String(value.boolean)}</>;
  if (value.integer !== null) return <>{value.integer}</>;
  if (value.strings !== null) return <>[ {value.strings.map((item) => JSON.stringify(item)).join(" ")} ]</>;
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
    <div className="flex min-w-0 flex-col gap-1.5">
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
    </div>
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
    <div className="flex min-w-0 flex-col gap-1.5">
      <SectionTitle>Outputs</SectionTitle>
      <Card size="sm" className="px-4 py-3 text-label">
        {body}
      </Card>
    </div>
  );
}
