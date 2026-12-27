import type { FlakeLock, NixAttr, NixOutputs, NixValue } from "$/flake";
import { flakeInfo, projectRefs, resolveRevision } from "$/reads";
import type { TackConfig, TackView } from "$/tack";
import { FlakeAttrInspectorCard } from "@/components/ci/flake-attr-inspector";
import { FlakeCveCard } from "@/components/ci/flake-cves";
import { FlakeDependentsCard } from "@/components/ci/flake-dependents";
import { FlakeEffectsCard } from "@/components/ci/flake-effects";
import { FlakeFleetCard } from "@/components/ci/flake-fleet";
import { FlakeHistory } from "@/components/ci/flake-history";
import { FlakeReproducibilityCard } from "@/components/ci/flake-repro";
import { FlakeScratchCard } from "@/components/ci/flake-scratch";
import { LockUpdatesCard } from "@/components/ci/lock-updates";
import { NixModuleOptionsCard } from "@/components/ci/nix-options";
import { EmptyState } from "@/components/empty-state";
import { Problem, settle } from "@/components/problem";
import { FlakeInputsCard } from "@/components/project-flake-inputs";
import { FlakeOutputs } from "@/components/project-flake-outputs";
import { FlakeBinaryCache, UseFlake } from "@/components/project-flake-use";
import { FlakeRevisionBar } from "@/components/project-nix-quick";
import { TackInputsCard } from "@/components/project-tack-inputs";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Table, TableBody, TableCell, TableRow } from "@/components/ui/table";
import { shortId } from "@/lib/format";
import { codeHref, commitRev } from "@/lib/project-route";
import { latestTackTimestamp } from "@/lib/tack";

/**
 * The Flake section: `/{owner}/{project}/flake[/{rev}]`, what `flake.nix` and `flake.lock` in the root
 * directory of the revision `rev` (the default bookmark when absent) say, read without evaluating
 * anything: the description, the inputs with their locked revisions, and the names of the
 * `outputs` function's arguments. The evaluated outputs of the exact commit fill the Outputs
 * table from an offline sandbox, in their own client component so that they never hold up the
 * static read.
 */
export async function ProjectFlake({ path, rev }: { path: string; rev: string | null }) {
  const [view, refs] = await Promise.all([
    settle(flakeInfo(path, rev)),
    projectRefs(path).catch(() => null),
  ]);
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
    // The cards keep what they loaded, which is not that of another project.
    <div key={path} className="flex min-w-0 flex-col gap-3">
      <header className="flex min-w-0 flex-wrap items-start gap-3">
        <div className="flex min-w-0 flex-1 basis-72 flex-col gap-1.5">
          <h1 className="font-display text-lead text-foreground">
            {hasFlake ? "flake.nix" : ".tack/pins.toml"}
          </h1>
          {description !== null && <p className="text-label text-foreground">{description}</p>}
          <p className="flex flex-wrap items-center gap-x-1.5 text-caption text-muted-foreground">
            <span>evaluated at</span>
            {view.rev !== commitRev(view.commit.commitId) && <span className="font-mono wrap-anywhere">{trunkLabel(view.rev)}</span>}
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
        <div className="flex min-w-0 flex-wrap items-center gap-2">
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
        <div className="w-full">
          <FlakeRevisionBar
            key={view.rev}
            path={path}
            currentRev={view.rev}
            currentCommit={view.commit.commitId}
            refs={refs}
          />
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
            cachePublicKey={view.cachePublicKey}
          />
          <FlakeOutputs
            key={view.commit.commitId}
            path={path}
            commit={view.commit.commitId}
            evaluate={view.entrypoint !== null}
            hasFlake={nix !== null}
            staticDescription={description}
          />
          {nix !== null && (
            <FlakeAttrInspectorCard key={view.commit.commitId} path={path} rev={view.commit.commitId} />
          )}
          <FlakeFleetCard path={path} />
          <FlakeDependentsCard key={`${path} ${rev ?? ""}`} path={path} rev={rev} />
          <FlakeEffectsCard path={path} />
          <FlakeReproducibilityCard path={path} />
          <FlakeCveCard path={path} />
          <FlakeHistory path={path} />
          <NixModuleOptionsCard path={path} commit={view.commit.commitId} />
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
            <FlakeInputsCard
              path={path}
              declared={nix?.inputs ?? []}
              lock={view.lock}
              title={tack !== null ? "Flake inputs" : "Inputs"}
            />
          )}
          <FlakeBinaryCache path={path} publicKey={view.cachePublicKey} summary={view.cacheSummary} />
          <FlakeScratchCard path={path} />
          {(view.lock !== null || tack?.lock !== null) && <LockUpdatesCard path={path} />}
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
