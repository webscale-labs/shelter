import type { FlakeLock, LockNode, NixAttr, NixInput, NixOutputs, NixValue } from "$/flake";
import { flakeInfo, resolveRevision } from "$/reads";
import type { TackConfig, TackView } from "$/tack";
import { EmptyState } from "@/components/empty-state";
import { Problem, settle } from "@/components/problem";
import { FlakeOutputs } from "@/components/project-flake-outputs";
import { FlakeBinaryCache, UseFlake } from "@/components/project-flake-use";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Table, TableBody, TableCell, TableRow } from "@/components/ui/table";
import { type FlakeInput, flakeInputs, refLabel } from "@/lib/flake";
import { shortId } from "@/lib/format";
import { codeHref } from "@/lib/project-route";
import { latestTackTimestamp, type TackPin, tackInputs, tackSourceLabel } from "@/lib/tack";

/**
 * The Flake section: `/{owner}/{project}/flake[/{rev}]`, what `flake.nix` and `flake.lock` in the root
 * directory of the revision `rev` (the default bookmark when absent) say, read without evaluating
 * anything: the description, the inputs with their locked revisions, and the names of the
 * `outputs` function's arguments. The evaluated outputs of the exact commit fill the Outputs
 * table from an offline sandbox, in their own client component so that they never hold up the
 * static read.
 */
export async function ProjectFlake({ path, rev }: { path: string; rev: string | null }) {
  const view = await settle(flakeInfo(path, rev));
  if (view !== null && "failed" in view) return <Problem message={view.failed} />;
  if (view === null) {
    // A trunk push that removes flake.nix still has an output diff.
    const commit = await resolveRevision(path, rev || "trunk()").catch(() => null);
    return (
      <div className="flex min-w-0 flex-col gap-3">
        <EmptyState title="No flake or Tack pinset">
          {rev === null ? "The default bookmark" : <span className="font-mono">{rev}</span>} has no flake.nix,
          flake.lock, or .tack/pins.toml in its root directory.
        </EmptyState>
        {commit && (
          <FlakeOutputs key={commit.commit.commitId} path={path} commit={commit.commit.commitId} evaluate={false} />
        )}
      </div>
    );
  }
  const nix = view.nix;
  const tack = view.tack;
  const hasFlake = nix !== null || view.lock !== null;
  const description = nix?.description?.string ?? null;
  const lockedAt = latestInputDate(view.lock, tack);
  return (
    <div className="flex min-w-0 flex-col gap-3">
      <header className="flex min-w-0 flex-wrap items-start gap-3">
        <div className="flex min-w-0 flex-1 flex-col gap-1.5">
          <h1 className="font-display text-lead text-foreground">
            {hasFlake ? "flake.nix" : ".tack/pins.toml"}
          </h1>
          {description !== null && <p className="text-label text-foreground">{description}</p>}
          <p className="flex flex-wrap items-center gap-x-1.5 text-caption text-muted-foreground">
            <span>evaluated at</span>
            <span className="font-mono">{trunkLabel(view.rev)}</span>
            <span className="font-mono">{view.commit.changeId.slice(0, Math.max(7, view.commit.changePrefixLen))}</span>
            <span>·</span>
            <span className="font-mono">{shortId(view.commit.commitId)}</span>
            <span>·</span>
            <Time value={view.commit.committer.timestamp} prefix="last changed" />
            {lockedAt !== null && (
              <>
                <span>·</span>
                <Time value={lockedAt.toISOString()} prefix="inputs locked" />
              </>
            )}
          </p>
        </div>
        <div className="flex shrink-0 flex-wrap items-center gap-2">
          {tack?.lock !== null && tack !== null && (
            <Button variant="secondary" render={<a href={codeHref(path, view.rev, ".tack/pins.lock.json")} />}>
              pins.lock.json
            </Button>
          )}
          {tack?.config !== null && tack !== null && (
            <Button variant="secondary" render={<a href={codeHref(path, view.rev, ".tack/pins.toml")} />}>
              View pins.toml
            </Button>
          )}
          {nix === null && view.entrypoint !== null && (
            <Button variant="secondary" render={<a href={codeHref(path, view.rev, view.entrypoint)} />}>
              View {view.entrypoint}
            </Button>
          )}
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
          <AlertTitle>
            {view.problems.length === 1 ? "A problem" : "Some problems"} reading{" "}
            {hasFlake ? "the flake" : "the Tack pinset"}
          </AlertTitle>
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
          <UseFlake
            path={path}
            commit={view.commit.commitId}
            hasFlake={nix !== null}
            hasTack={tack !== null}
          />
          <FlakeOutputs
            key={view.commit.commitId}
            path={path}
            commit={view.commit.commitId}
            evaluate={view.entrypoint !== null}
          />
          {tack?.config && <TackSettings config={tack.config} />}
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
          {tack !== null && <TackInputsCard tack={tack} title={hasFlake ? "Tack inputs" : "Inputs"} />}
          {hasFlake && (
            <InputsCard
              inputs={flakeInputs(nix?.inputs ?? [], view.lock)}
              title={tack !== null ? "Flake inputs" : "Inputs"}
            />
          )}
          <FlakeBinaryCache path={path} publicKey={view.cachePublicKey} />
        </aside>
      </div>
    </div>
  );
}

/** The revision as a short label: `trunk()` reads as `trunk`. */
function trunkLabel(rev: string): string {
  return rev === "trunk()" ? "trunk" : rev;
}

function SectionTitle({ children }: { children: React.ReactNode }) {
  return <h2 className="text-label font-bold text-foreground">{children}</h2>;
}

/** The latest `lastModified` of `flake.lock` and `.tack/pins.lock.json`, as the time the inputs were locked. */
function latestInputDate(lock: FlakeLock | null, tack: TackView | null): Date | null {
  let latest: number | null = latestTackTimestamp(tack?.lock ?? null);
  for (const node of lock?.nodes ?? []) {
    const value = node.locked?.lastModified ?? null;
    if (value !== null && (latest === null || value > latest)) latest = value;
  }
  return latest === null ? null : modifiedDate(latest);
}

/** The Tack pinset's inputs, grouped by Tack group when present. */
function TackInputsCard({ tack, title }: { tack: TackView; title: string }) {
  const pins = tackInputs(tack);
  const ungrouped = pins.filter((pin) => !pin.declared?.group);
  const grouped = new Map<string, TackPin[]>();
  for (const pin of pins) {
    const group = pin.declared?.group;
    if (!group) continue;
    const list = grouped.get(group) ?? [];
    list.push(pin);
    grouped.set(group, list);
  }
  const groupEntries = [...grouped.entries()].sort(([a], [b]) => a.localeCompare(b));
  return (
    <Card className="min-w-0 gap-2">
      <div className="flex items-center gap-1.5">
        <h2 className="text-label font-bold text-foreground">{title}</h2>
        {tack.config?.recomposable && (
          <Badge tone="outline" size="sm">
            recomposable
          </Badge>
        )}
      </div>
      {pins.length === 0 ? (
        <p className="text-caption text-muted-foreground">The Tack pinset declares no inputs.</p>
      ) : (
        <div className="flex min-w-0 flex-col gap-2">
          {ungrouped.map((pin) => (
            <TackPinRow key={pin.name} pin={pin} />
          ))}
          {groupEntries.map(([group, items]) => (
            <div key={group} className="flex min-w-0 flex-col gap-1.5 border-t border-border pt-2">
              <span className="font-mono text-caption font-bold text-muted-foreground">{group}</span>
              {items.map((pin) => (
                <TackPinRow key={pin.name} pin={pin} />
              ))}
            </div>
          ))}
        </div>
      )}
    </Card>
  );
}

function TackPinRow({ pin }: { pin: TackPin }) {
  const date = modifiedDate(pin.locked?.lastModified ?? null);
  const pinType = pin.declared?.pinType;
  return (
    <div className="flex min-w-0 items-center gap-1.5">
      <div className="flex min-w-0 flex-col gap-px text-caption leading-4">
        <span className="flex flex-wrap items-center gap-1 font-mono font-bold text-foreground">
          {pin.name}
          {pinType && pinType !== "flake" && (
            <Badge tone="outline" size="sm">
              {pinType}
            </Badge>
          )}
          {pin.declared?.frozen && (
            <Badge tone="warning" size="sm" title={`frozen: ${pin.declared.frozen}`}>
              frozen
            </Badge>
          )}
          {pin.locked?.signedBy && (
            <Badge tone="success" size="sm" title={`Signed by ${pin.locked.signedBy}`}>
              signed
            </Badge>
          )}
          {pin.locked?.patched && (
            <Badge tone="outline" size="sm">
              patched
            </Badge>
          )}
        </span>
        <span className="truncate font-mono text-muted-foreground" title={tackSourceLabel(pin)}>
          {tackSourceLabel(pin)}
        </span>
      </div>
      <div className="flex-1" />
      {date && (
        <span className="shrink-0 text-caption text-muted-foreground">
          <Time value={date.toISOString()} />
        </span>
      )}
    </div>
  );
}

function TackSettings({ config }: { config: TackConfig }) {
  const hasExtra =
    config.shorturls.length > 0 ||
    config.allFollow.length > 0 ||
    config.omitInputs.length > 0 ||
    config.signers.length > 0;
  if (!hasExtra) return null;
  return (
    <details className="text-caption">
      <summary className="cursor-pointer text-muted-foreground">Tack settings</summary>
      <div className="mt-2 flex flex-col gap-3">
        {config.allFollow.length > 0 && (
          <div className="flex min-w-0 flex-col gap-1.5">
            <SectionTitle>all_follow</SectionTitle>
            <Table>
              <TableBody>
                {config.allFollow.map((rule) => (
                  <TableRow key={`${rule.target}:${rule.aliases.join(",")}`}>
                    <TableCell className="w-0 align-top font-mono">{rule.target}</TableCell>
                    <TableCell className="align-top font-mono text-muted-foreground whitespace-normal">
                      {rule.aliases.join(", ")}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        )}
        {config.shorturls.length > 0 && (
          <div className="flex min-w-0 flex-col gap-1.5">
            <SectionTitle>shorturls</SectionTitle>
            <Table>
              <TableBody>
                {config.shorturls.map((entry) => (
                  <TableRow key={entry.key}>
                    <TableCell className="w-0 align-top font-mono">{entry.key}</TableCell>
                    <TableCell className="align-top font-mono text-muted-foreground whitespace-normal">
                      {entry.value}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </div>
        )}
        {config.omitInputs.length > 0 && (
          <p className="text-caption text-muted-foreground">
            <span className="font-semibold text-foreground">Omitted inputs:</span>{" "}
            <span className="font-mono">{config.omitInputs.join(", ")}</span>
          </p>
        )}
        {config.signers.length > 0 && (
          <p className="text-caption text-muted-foreground">
            <span className="font-semibold text-foreground">Signers:</span>{" "}
            <span className="font-mono">{config.signers.join(", ")}</span>
          </p>
        )}
      </div>
    </details>
  );
}

/** The flake's inputs as the sidebar lists them: where each comes from and when it was locked. */
function InputsCard({ inputs, title }: { inputs: FlakeInput[]; title: string }) {
  return (
    <Card className="min-w-0 gap-2">
      <h2 className="text-label font-bold text-foreground">{title}</h2>
      {inputs.length === 0 ? (
        <p className="text-caption text-muted-foreground">The flake declares no inputs.</p>
      ) : (
        inputs.map(({ name, declared, node }) => {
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
                  <Time value={date.toISOString()} />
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
  return <Dynamic source={value.dynamic ?? ""} />;
}

/** A value that only evaluation knows: a badge with its source. */
function Dynamic({ source }: { source: string }) {
  return (
    <span className="inline-flex max-w-full items-center gap-2" title={source}>
      <Badge tone="warning" size="sm">
        dynamic
      </Badge>
      <code className="truncate font-mono text-caption text-muted-foreground">{source}</code>
    </span>
  );
}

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
    body = <Dynamic source={outputs.dynamic} />;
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
