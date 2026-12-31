"use client";

import * as React from "react";
import { type Reactive, useReactive } from "@treatjs/reactive";
import type { RollBackData } from "$/app_change";
import { publishSite } from "$/site_previews";
import { deploySite, type ProjectSites, projectSites, restartApp, rollBackSite, type SiteDeployment } from "$/sites";
import { useLoad, useTask } from "@/components/requests";
import { AppFailure, AppLogButton, AppState, EndStuckApp } from "@/components/site-app";
import { ClosingInputs, FailureReason } from "@/components/site-notes";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogContent,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { formatSize, shortId } from "@/lib/format";
import { changeHref } from "@/lib/project-route";

/** How soon the card asks again what an app does: nothing else tells that it started or stopped. */
const askAgain = ({ production }: ProjectSites) =>
  production?.app ? (production.app.state === "starting" || production.app.doing !== null ? 2000 : 10_000) : null;

/**
 * The production site of the project at `path`: its address, what is online, and for maintainers the way
 * back to earlier deployments and to trunk. For an app also what it does, and its log. `live` changes with each deployment. Shows nothing without a
 * site.
 */
export function FlakeSiteCard({ path, live }: { path: string; live: Reactive<number> }) {
  const { data: stamp } = useReactive(live);
  const { data: sites, error: loadError, setData } = useLoad(() => projectSites(path), [path], { refreshOn: [stamp], pollMs: askAgain });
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
  const { app } = production;

  return (
    <Card className="min-w-0 gap-3">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <h2 className="text-label font-bold text-foreground">Site</h2>
        <a href={production.url} className="min-w-0 font-mono text-caption break-all text-accent hover:text-accent-hover hover:underline">
          {production.url}
        </a>
        {app && <AppState app={app} />}
        <div className="ms-auto flex flex-wrap items-center gap-2">
          {app?.log && <AppLogButton path={path} />}
          {app && app.storesSince !== null && sites.canMaintain && (
            <EndStuckApp path={path} since={app.storesSince} ended={setData}>Restart</EndStuckApp>
          )}
          {app && app.storesSince === null && sites.canMaintain && (
            <Button
              type="button"
              size="sm"
              variant="secondary"
              disabled={busy}
              onClick={() => void run(async () => setData(await restartApp(path)))}
            >
              Restart
            </Button>
          )}
          {sites.canMaintain && (
            <Button
              type="button"
              size="sm"
              variant="secondary"
              disabled={busy}
              onClick={() => void run(async () => setData(await deploySite(path)))}
            >
              Deploy trunk
            </Button>
          )}
        </div>
      </div>
      {app?.data && (
        <p className={app.data.used >= app.data.size * 0.9 ? "text-caption text-warning" : "text-caption text-muted-foreground"}>
          Data: {formatSize(app.data.used)} of {formatSize(app.data.size)}
        </p>
      )}
      {app && <AppFailure app={app} />}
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
                  <RollBack deployment={deployment} busy={busy}
                    start={(data, untried) => void run(async () => setData(await rollBackSite(path, deployment.id, data, untried)))} />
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

/** Puts `deployment` online again. If its app stores data, someone says first which it gets. */
function RollBack({ deployment, busy, start }: {
  deployment: SiteDeployment;
  busy: boolean;
  start: (data: RollBackData, untried: boolean) => void;
}) {
  const [open, setOpen] = React.useState(false);
  const [data, setData] = React.useState<RollBackData>("keep");
  const [untried, setUntried] = React.useState(false);
  const button = <Button type="button" size="sm" variant="ghost" className="ms-auto" disabled={busy} />;
  if (!deployment.storesData) return React.cloneElement(button, { onClick: () => start("keep", false) }, "Roll back");

  return (
    <AlertDialog open={open} onOpenChange={(open) => { setOpen(open); setData("keep"); setUntried(false); }}>
      <AlertDialogTrigger render={button}>Roll back</AlertDialogTrigger>
      <AlertDialogContent>
        <AlertDialogHeader title={`Roll back to ${shortId(deployment.commitId)}?`}>
          The app stores data. What it has now becomes a backup.
        </AlertDialogHeader>
        <RadioGroup aria-label="Data" value={data} className="gap-2" onValueChange={(value) => setData(value as RollBackData)}>
          <label className="flex cursor-pointer items-start gap-2.5 text-caption">
            <RadioGroupItem value="keep" className="mt-0.5" />
            <span>Keep the data of today</span>
          </label>
          {deployment.dataBefore !== null && (
            <label className="flex cursor-pointer items-start gap-2.5 text-caption">
              <RadioGroupItem value="before" className="mt-0.5" />
              <span>
                Take the data of <Time value={deployment.dataBefore} format="dateTime" />, from just before a newer version got it
              </span>
            </label>
          )}
        </RadioGroup>
        <label className="flex items-start gap-2.5 text-caption">
          <Checkbox checked={untried} onCheckedChange={setUntried} className="mt-0.5" />
          <span>Don’t try it on a copy of the data first. The try can take some minutes.</span>
        </label>
        <AlertDialogFooter>
          <AlertDialogAction onClick={() => { setOpen(false); start(data, untried); }}>Roll back</AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

function DeploymentState({ deployment }: { deployment: SiteDeployment }) {
  if (deployment.active) return <Badge tone="success" size="sm">online</Badge>;
  if (deployment.state === "waiting") return <Badge tone="warning" size="sm">waiting</Badge>;
  if (deployment.state === "failed") return <Badge tone="danger" size="sm">failed</Badge>;
  return null;
}
