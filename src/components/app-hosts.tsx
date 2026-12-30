"use client";

import * as React from "react";
import { type AppHostSummary, allowAppHost, appHosts, removeAppHost } from "$/app_hosts";
import type { AppEnvironment } from "$/enums";
import { Choice, ENVIRONMENTS } from "@/components/app-secrets";
import { useLoad, useTask } from "@/components/requests";
import { SettingsError } from "@/components/settings-nav";
import { TextField } from "@/components/text-field";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";

/** Whether `host` names a port. An IPv6 address is in brackets. */
const hasPort = (host: string) => /:\d+$/.test(host);

/** The hosts that the apps of the project at `path` may reach, with those of production and of previews side by side. */
export function AppHosts({ path }: { path: string }) {
  const settings = useLoad(() => appHosts(path), [path]);
  const changing = useTask();
  const saving = useTask();
  const busy = changing.busy || saving.busy;
  const [host, setHost] = React.useState("");
  const [environment, setEnvironment] = React.useState<AppEnvironment>("production");
  const [allowPrivate, setAllowPrivate] = React.useState(false);

  const byHost = new Map<string, Partial<Record<AppEnvironment, AppHostSummary>>>();
  for (const allowed of settings.data?.hosts ?? []) {
    byHost.set(allowed.host, { ...byHost.get(allowed.host), [allowed.environment]: allowed });
  }

  const save = (event: React.FormEvent) => {
    event.preventDefault();
    void saving.run(async () => {
      await allowAppHost(path, { host: host.trim(), environment, allowPrivate });
      setHost("");
      setAllowPrivate(false);
      settings.reload();
    });
  };

  const cell = (host: string, environment: AppEnvironment, allowed: AppHostSummary | undefined) => {
    const where = `${host} for ${ENVIRONMENTS[environment].toLowerCase()}`;
    const change = (work: () => Promise<unknown>) =>
      void changing.run(async () => {
        await work();
        settings.reload();
      });
    return (
      <TableCell key={environment} className="px-2 py-2 align-top whitespace-normal sm:px-3">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1.5 text-caption">
          {allowed ? (
            <>
              <span>Allowed</span>
              {allowed.allowPrivate && <Badge size="sm" tone="warning" title="May lead to private addresses">private</Badge>}
              <Button type="button" variant="secondary" size="sm" disabled={busy} aria-label={`Remove ${where}`}
                onClick={() => change(() => removeAppHost(path, environment, host))}>Remove</Button>
            </>
          ) : (
            <>
              <span className="text-muted-foreground">Not allowed</span>
              <Button type="button" variant="secondary" size="sm" disabled={busy} aria-label={`Allow ${where}`}
                onClick={() => change(() => allowAppHost(path, { host, environment, allowPrivate: false }))}>Allow</Button>
            </>
          )}
        </div>
      </TableCell>
    );
  };

  return (
    <div className="flex flex-col gap-3 border-t pt-4">
      <div className="grid gap-1">
        <h3 className="text-label font-semibold">Hosts of the app</h3>
        <p className="text-caption text-muted-foreground">
          {settings.data && (settings.data.network
            ? "The app reaches these hosts on these ports and no others, databases by their name as usual. HTTP secrets go only to hosts that are in this list, too."
            : "This server gives apps no network, so a version that needs a host allowed for production fails.")}
        </p>
      </div>
      {settings.error && <SettingsError>The hosts could not be loaded: {settings.error}</SettingsError>}
      {changing.error && <SettingsError>{changing.error}</SettingsError>}
      <Table className="table-fixed">
        <TableHeader>
          <TableRow>
            <TableHead className="w-[34%] px-2 py-2 align-top sm:px-3">Host</TableHead>
            <TableHead className="px-2 py-2 align-top sm:px-3">{ENVIRONMENTS.production}</TableHead>
            <TableHead className="px-2 py-2 align-top sm:px-3">{ENVIRONMENTS.preview}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {byHost.size === 0 && (
            <TableRow>
              <TableCell colSpan={3} className="text-caption text-muted-foreground">
                {settings.data ? "No hosts." : settings.error ? "" : "Loading the hosts…"}
              </TableCell>
            </TableRow>
          )}
          {[...byHost].map(([host, allowed]) => (
            <TableRow key={host}>
              <th scope="row" className="px-2 py-2.5 text-start align-top text-caption sm:px-3 sm:py-3.5">
                <span className="font-mono font-semibold break-all">{host}</span>
                {!hasPort(host) && <span className="block font-normal text-muted-foreground">Ports 80 and 443</span>}
              </th>
              {cell(host, "production", allowed.production)}
              {cell(host, "preview", allowed.preview)}
            </TableRow>
          ))}
        </TableBody>
      </Table>

      <form className="grid gap-2.5 rounded-md border p-3" onSubmit={save}>
        <p className="text-caption font-semibold">Allow host</p>
        <div className="grid items-start gap-2 sm:grid-cols-[2fr_1fr]">
          <TextField id="app-host" label="Host" value={host} onChange={setHost} placeholder="db.example.com:5432"
            hint={settings.data?.canAllowAll
              ? "Without a port, 80 and 443."
              : "Without a port, 80 and 443. Ports other than those of databases need a server admin."}
            className="font-mono" autoComplete="off" autoCapitalize="none" spellCheck={false} required />
          <Choice id="app-host-environment" label="Environment" items={ENVIRONMENTS} value={environment} onChange={setEnvironment} />
        </div>
        {settings.data?.canAllowAll && (
          <div className="grid gap-1 text-caption">
            <label className="flex items-center gap-2 self-start">
              <Checkbox checked={allowPrivate} onCheckedChange={setAllowPrivate} />
              Private addresses
            </label>
            <p className="text-muted-foreground">
              The name may then lead to any private address, also to this server itself. Whoever controls its DNS decides that.
            </p>
          </div>
        )}
        <div>
          <Button type="submit" disabled={busy}>Allow host</Button>
          {saving.error && <p role="alert" className="mt-2 text-caption text-destructive">{saving.error}</p>}
        </div>
      </form>
    </div>
  );
}
