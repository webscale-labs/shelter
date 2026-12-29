"use client";

import { type Reactive, useReactive } from "@treatjs/reactive";
import { publishSite } from "$/site_previews";
import { deploySite, projectSites, rollBackSite, type SiteDeployment } from "$/sites";
import { useLoad, useTask } from "@/components/requests";
import { ClosingInputs, FailureReason } from "@/components/site-notes";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";

/**
 * The production site of the project at `path`: its address, what is online, and for maintainers the way
 * back to earlier deployments and to trunk. `live` changes with each deployment. Shows nothing without a
 * site.
 */
export function FlakeSiteCard({ path, live }: { path: string; live: Reactive<number> }) {
  const { data: stamp } = useReactive(live);
  const { data: sites, error: loadError, setData } = useLoad(() => projectSites(path), [path], { refreshOn: [stamp] });
  const { busy, error, run } = useTask();

  if (loadError !== null && sites === undefined) {
    return (
      <Alert tone="danger">
        <AlertTitle>Could not load the site</AlertTitle>
        <AlertDescription>{loadError}</AlertDescription>
      </Alert>
    );
  }
  const production = sites?.production;
  if (!production) return null;

  return (
    <Card className="min-w-0 gap-3">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Site</h2>
        <a href={production.url} className="min-w-0 font-mono text-caption break-all text-accent hover:text-accent-hover hover:underline">
          {production.url}
        </a>
        {sites.canMaintain && (
          <Button
            type="button"
            size="sm"
            variant="secondary"
            className="ms-auto"
            disabled={busy}
            onClick={() => void run(async () => setData(await deploySite(path)))}
          >
            Deploy trunk
          </Button>
        )}
      </div>
      {error && (
        <p role="alert" className="text-caption text-destructive">
          {error}
        </p>
      )}
      {production.problem !== null && <p className="text-caption">{production.problem}</p>}
      {production.deployments.length > 0 && (
        <ul className="divide-y divide-border">
          {production.deployments.map((deployment) => (
            <li key={deployment.id} className="flex flex-col gap-1 py-2 text-caption first:pt-0 last:pb-0">
              <div className="flex min-h-7 flex-wrap items-center gap-2">
                <DeploymentState deployment={deployment} />
                <a
                  href={changeHref(path, deployment.commitId)}
                  className="font-mono text-accent hover:text-accent-hover hover:underline"
                >
                  {shortId(deployment.commitId)}
                </a>
                <Time value={deployment.createdAt} className="text-muted-foreground" />
                {sites.canMaintain && deployment.state === "ready" && !deployment.active && (
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    className="ms-auto"
                    disabled={busy}
                    onClick={() => void run(async () => setData(await rollBackSite(path, deployment.id)))}
                  >
                    Roll back
                  </Button>
                )}
              </div>
              {deployment.state === "waiting" && (
                <div className="flex flex-wrap items-center gap-2">
                  <ClosingInputs named={deployment.privateInputs} hidden={deployment.hiddenInputs} />
                  {sites.canMaintain && !deployment.hiddenInputs && (
                    <Button
                      type="button"
                      size="sm"
                      variant="secondary"
                      disabled={busy}
                      onClick={() => void run(async () => setData(await publishSite(path, deployment.id, deployment.privateInputs)))}
                    >
                      Publish anyway
                    </Button>
                  )}
                </div>
              )}
              {deployment.reason !== null && <FailureReason text={deployment.reason} />}
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}

function DeploymentState({ deployment }: { deployment: SiteDeployment }) {
  if (deployment.active) return <Badge tone="success" size="sm">online</Badge>;
  if (deployment.state === "waiting") return <Badge tone="warning" size="sm">waiting</Badge>;
  if (deployment.state === "failed") return <Badge tone="danger" size="sm">failed</Badge>;
  return null;
}
