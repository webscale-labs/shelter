"use client";

import * as React from "react";
import { type AppSecretSummary, appSecrets, deleteAppSecret, upsertAppSecret } from "$/app_access";
import type { AppEnvironment } from "$/enums";
import { useLoad, useTask } from "@/components/requests";
import { SettingsError } from "@/components/settings-nav";
import { TextField } from "@/components/text-field";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { splitList } from "@/lib/format";

export const ENVIRONMENTS: Record<AppEnvironment, string> = { production: "Production", preview: "Preview" };

const KINDS = { file: "File", http_header: "HTTP header" };

type Fields = {
  name: string;
  environment: AppEnvironment;
  kind: keyof typeof KINDS;
  headerName: string;
  allowedHosts: string;
  value: string;
};

const EMPTY: Fields = { name: "", environment: "production", kind: "file", headerName: "", allowedHosts: "", value: "" };

/** The secrets of the apps of the project at `path`, with those of production and of previews side by side. */
export function AppSecrets({ path }: { path: string }) {
  const secrets = useLoad(() => appSecrets(path), [path]);
  const removing = useTask();
  const saving = useTask();
  const busy = removing.busy || saving.busy;
  const [fields, setFields] = React.useState(EMPTY);
  const value = React.useRef<HTMLTextAreaElement>(null);
  const edit = (change: Partial<Fields>) => setFields((fields) => ({ ...fields, ...change }));

  const byName = new Map<string, Partial<Record<AppEnvironment, AppSecretSummary>>>();
  for (const secret of secrets.data ?? []) {
    byName.set(secret.name, { ...byName.get(secret.name), [secret.environment]: secret });
  }

  /** Lets the form ask for the value that `name` gets in `environment`, where it may have one. */
  const ask = (name: string, environment: AppEnvironment, old: AppSecretSummary | undefined) => {
    setFields({
      ...EMPTY,
      name,
      environment,
      kind: old?.kind === "http_header" ? "http_header" : "file",
      headerName: old?.headerName ?? "",
      allowedHosts: old?.allowedHosts.join(", ") ?? "",
    });
    value.current?.focus();
  };

  const save = (event: React.FormEvent) => {
    event.preventDefault();
    const isHttp = fields.kind === "http_header";
    void saving.run(async () => {
      await upsertAppSecret(path, {
        name: fields.name.trim(),
        environment: fields.environment,
        kind: fields.kind,
        headerName: isHttp ? fields.headerName.trim() || null : null,
        allowedHosts: isHttp ? splitList(fields.allowedHosts) : [],
        value: fields.value,
      });
      setFields({ ...EMPTY, environment: fields.environment, kind: fields.kind });
      secrets.reload();
    });
  };

  const cell = (name: string, environment: AppEnvironment, secret: AppSecretSummary | undefined) => {
    const of = `${name} of ${ENVIRONMENTS[environment].toLowerCase()}`;
    return (
      <TableCell key={environment} className="px-2 py-2 align-top whitespace-normal sm:px-3">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1.5 text-caption">
          {secret ? (
            <>
              <Badge size="sm" tone="neutral">{secret.kind === "http_header" ? "HTTP" : "file"}</Badge>
              <span className="text-muted-foreground">v{secret.version}</span>
              <Button type="button" variant="secondary" size="sm" disabled={busy} aria-label={`Replace ${of}`}
                onClick={() => ask(name, environment, secret)}>Replace</Button>
              <Button type="button" variant="secondary" size="sm" disabled={busy} aria-label={`Remove ${of}`}
                onClick={() => void removing.run(async () => {
                  await deleteAppSecret(path, environment, name);
                  secrets.reload();
                })}>Remove</Button>
              {secret.allowedHosts.length > 0 && (
                <span className="w-full font-mono break-all text-muted-foreground">{secret.allowedHosts.join(", ")}</span>
              )}
            </>
          ) : (
            <>
              <span className="text-muted-foreground">No value</span>
              <Button type="button" variant="secondary" size="sm" disabled={busy} aria-label={`Add ${of}`}
                onClick={() => ask(name, environment, undefined)}>Add</Button>
            </>
          )}
        </div>
      </TableCell>
    );
  };

  return (
    <div className="flex flex-col gap-3 border-t pt-4">
      <h3 className="text-label font-semibold">Secrets of the app</h3>
      {secrets.error && <SettingsError>The secrets could not be loaded: {secrets.error}</SettingsError>}
      {removing.error && <SettingsError>{removing.error}</SettingsError>}
      <Table className="table-fixed">
        <TableHeader>
          <TableRow>
            <TableHead className="w-[30%] px-2 py-2 align-top sm:px-3">Name</TableHead>
            <TableHead className="px-2 py-2 align-top sm:px-3">{ENVIRONMENTS.production}</TableHead>
            <TableHead className="px-2 py-2 align-top whitespace-normal sm:px-3">
              {ENVIRONMENTS.preview}
              <p className="text-xs">
                Use test data only: contributors can read these values, and all previews share them.
              </p>
            </TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {byName.size === 0 && (
            <TableRow>
              <TableCell colSpan={3} className="text-caption text-muted-foreground">
                {secrets.data ? "No secrets." : secrets.error ? "" : "Loading the secrets…"}
              </TableCell>
            </TableRow>
          )}
          {[...byName].map(([name, secret]) => (
            <TableRow key={name}>
              <th scope="row" className="px-2 py-2.5 text-start align-top font-mono text-caption font-semibold break-all sm:px-3 sm:py-3.5">{name}</th>
              {cell(name, "production", secret.production)}
              {cell(name, "preview", secret.preview)}
            </TableRow>
          ))}
        </TableBody>
      </Table>

      <form className="grid gap-2.5 rounded-md border p-3" onSubmit={save}>
        <p className="text-caption font-semibold">Add or replace secret</p>
        <div className="grid gap-2 sm:grid-cols-3">
          <TextField id="app-secret-name" label="Name" value={fields.name} onChange={(name) => edit({ name })}
            className="font-mono" autoComplete="off" autoCapitalize="none" spellCheck={false} required />
          <Choice id="app-secret-environment" label="Environment" items={ENVIRONMENTS} value={fields.environment}
            onChange={(environment) => edit({ environment })} />
          <Choice id="app-secret-kind" label="Kind" items={KINDS} value={fields.kind} onChange={(kind) => edit({ kind })} />
        </div>
        {fields.kind === "http_header" && (
          <div className="grid gap-2 sm:grid-cols-2">
            <TextField id="app-secret-hosts" label="Allowed hosts (comma-separated)" value={fields.allowedHosts}
              onChange={(allowedHosts) => edit({ allowedHosts })} placeholder="api.example.com" required />
            <TextField id="app-secret-header" label="HTTP header name (optional; defaults to authorization)"
              value={fields.headerName} onChange={(headerName) => edit({ headerName })} placeholder="authorization" />
          </div>
        )}
        <div className="grid gap-1">
          <Label htmlFor="app-secret-value">Value (write-only)</Label>
          {/* A one-line field drops the line breaks of keys and files. */}
          <Textarea id="app-secret-value" ref={value} rows={3} autoComplete="off" spellCheck={false}
            className="font-mono text-xs" value={fields.value} onChange={(event) => edit({ value: event.target.value })} required />
        </div>
        <div>
          <Button type="submit" disabled={busy}>Save secret</Button>
          {saving.error && <p role="alert" className="mt-2 text-caption text-destructive">{saving.error}</p>}
        </div>
      </form>
    </div>
  );
}

/** One of `items`, the labels by value. */
export function Choice<Value extends string>({ id, label, items, value, onChange }: {
  id: string;
  label: string;
  items: Record<Value, string>;
  value: Value;
  onChange: (value: Value) => void;
}) {
  return (
    <div className="grid gap-1">
      <Label htmlFor={id}>{label}</Label>
      <Select<Value> items={items} value={value} onValueChange={(value) => value !== null && onChange(value)}>
        <SelectTrigger id={id} fit="widest">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {(Object.keys(items) as Value[]).map((value) => <SelectItem key={value} value={value}>{items[value]}</SelectItem>)}
        </SelectContent>
      </Select>
    </div>
  );
}
