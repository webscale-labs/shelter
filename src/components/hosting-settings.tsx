"use client";

import * as React from "react";
import { refresh } from "@treatjs/client";
import { type HostingSettings, openProduction, setProduction } from "$/sites";
import { useTask } from "@/components/requests";
import { SettingsError, SettingsSection } from "@/components/settings-nav";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogContent,
  AlertDialogFooter,
  AlertDialogHeader,
} from "@/components/ui/alert-dialog";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";

const audiences = { readers: "Readers of the project", everyone: "Everyone" };

/** The Hosting section of the settings of the project at `path`: whether its site is online, and for whom. */
export function HostingSettingsSection({ path, settings }: { path: string; settings: HostingSettings }) {
  const [confirming, setConfirming] = React.useState(false);
  const { busy, error, run } = useTask();
  const url = settings.production;

  const change = (work: () => Promise<HostingSettings>) =>
    void run(async () => {
      await work();
      // The visibility dialog says whether the site is open, too.
      await refresh();
    });

  return (
    <SettingsSection id="hosting" title="Hosting">
      {error && <SettingsError>{error}</SettingsError>}
      <label className="flex items-center gap-2.5 self-start text-label">
        <Switch
          checked={url !== null}
          disabled={busy}
          onCheckedChange={(on) => (on ? change(() => setProduction(path, true)) : setConfirming(true))}
        />
        Production
      </label>
      {url !== null && (
        <a href={url} className="self-start font-mono text-label break-all text-accent hover:text-accent-hover hover:underline">
          {url}
        </a>
      )}
      {url !== null && !settings.isPublic && (
        <div className="flex flex-wrap items-center gap-2 text-label">
          <label htmlFor="hosting-audience">Open to</label>
          <Select<string>
            items={audiences}
            value={settings.everyone ? "everyone" : "readers"}
            disabled={busy}
            onValueChange={(audience) => {
              if (audience !== null) change(() => openProduction(path, audience === "everyone"));
            }}
          >
            <SelectTrigger id="hosting-audience" fit="widest">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {Object.entries(audiences).map(([value, label]) => <SelectItem key={value} value={value}>{label}</SelectItem>)}
            </SelectContent>
          </Select>
        </div>
      )}
      <AlertDialog open={confirming} onOpenChange={setConfirming}>
        <AlertDialogContent>
          <AlertDialogHeader title="Turn off hosting?">The site goes offline and its address is given up.</AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogAction
              onClick={() => {
                setConfirming(false);
                change(() => setProduction(path, false));
              }}
            >
              Turn off
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </SettingsSection>
  );
}
