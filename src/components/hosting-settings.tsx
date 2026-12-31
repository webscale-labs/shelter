"use client";

import * as React from "react";
import { refresh } from "@treatjs/client";
import { setCustomDomain } from "$/site_domains";
import { setPreviews } from "$/site_previews";
import { type HostingSettings, openProduction, setProduction } from "$/sites";
import { AppData } from "@/components/app-data";
import { AppHosts } from "@/components/app-hosts";
import { AppSecrets } from "@/components/app-secrets";
import { useTask } from "@/components/requests";
import { SettingsError, SettingsSection } from "@/components/settings-nav";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogContent,
  AlertDialogFooter,
  AlertDialogHeader,
} from "@/components/ui/alert-dialog";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";

const audiences = { readers: "Readers of the project", everyone: "Everyone" };

/** What a switch turns off after a confirmation. */
const goingOff = {
  production: { text: "The site goes offline and its address is given up. What an app has stored stays.", turnOff: (path: string) => setProduction(path, false) },
  previews: { text: "The previews go offline and their addresses are given up.", turnOff: (path: string) => setPreviews(path, false) },
};

/**
 * The Hosting section of the settings of the project at `path`: whether its site is online, and for whom,
 * whether its proposals have previews, and the secrets and hosts of its apps.
 */
export function HostingSettingsSection({ path, settings }: { path: string; settings: HostingSettings }) {
  const [confirming, setConfirming] = React.useState(false);
  // It stays while the dialog closes.
  const [off, setOff] = React.useState<keyof typeof goingOff>("production");
  const confirm = (what: keyof typeof goingOff) => {
    setOff(what);
    setConfirming(true);
  };
  const { busy, error, run } = useTask();
  const url = settings.production;
  const { customDomain } = settings;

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
          onCheckedChange={(on) => (on ? change(() => setProduction(path, true)) : confirm("production"))}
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
      {url !== null && settings.canSetDomain && (
        // The server may have stored the name in another form than it was typed.
        <CustomDomain key={customDomain} saved={customDomain ?? ""} target={new URL(url).hostname} busy={busy}
          save={(domain) => change(() => setCustomDomain(path, domain))} />
      )}
      {customDomain !== null && !settings.canSetDomain && (
        <dl className="flex flex-wrap items-baseline gap-2 text-label">
          <dt>Custom domain</dt>
          <dd className="min-w-0 font-mono break-all">{customDomain}</dd>
        </dl>
      )}
      <label className="flex items-center gap-2.5 self-start text-label">
        <Switch
          checked={settings.previews}
          disabled={busy}
          onCheckedChange={(on) => (on ? change(() => setPreviews(path, true)) : confirm("previews"))}
        />
        Previews
      </label>
      {settings.apps && <AppSecrets path={path} />}
      {settings.apps && <AppHosts path={path} />}
      {settings.apps && <AppData path={path} />}
      <AlertDialog open={confirming} onOpenChange={setConfirming}>
        <AlertDialogContent>
          <AlertDialogHeader title="Turn off hosting?">
            {off === "production" && customDomain !== null
              ? <>The site goes offline and its address and <span className="break-all">{customDomain}</span> are given up.</>
              : goingOff[off].text}
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogAction
              onClick={() => {
                setConfirming(false);
                change(() => goingOff[off].turnOff(path));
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

function CustomDomain({ saved, target, busy, save }: {
  saved: string;
  /** The host that the domain has to point to. */
  target: string;
  busy: boolean;
  save: (domain: string) => void;
}) {
  const [domain, setDomain] = React.useState(saved);

  return (
    <form
      className="flex flex-col gap-1.5"
      onSubmit={(event) => {
        event.preventDefault();
        save(domain);
      }}
    >
      <label htmlFor="hosting-domain" className="text-label">Custom domain</label>
      <div className="flex flex-wrap items-center gap-2">
        <Input id="hosting-domain" className="min-w-0 flex-1 font-mono max-sm:basis-full" value={domain} autoComplete="off"
          autoCapitalize="none" spellCheck={false} onChange={(event) => setDomain(event.target.value)} />
        <Button type="submit" variant="secondary" disabled={busy || domain.trim() === saved}>Save</Button>
      </div>
      {saved !== "" && (
        <p className="text-caption break-words text-muted-foreground">
          CNAME to <code className="font-mono break-all">{target}</code>
        </p>
      )}
    </form>
  );
}
