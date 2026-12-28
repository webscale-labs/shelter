"use client";

import * as React from "react";
import {
  type CreatedDebugToken,
  type JobDebugDetails,
  jobDebugInfo,
  mintJobDebugToken,
  revokeJobDebugToken,
} from "$/ci_debug";
import { DebugWorkbench } from "@/components/ci/debug-workbench";
import { useLoad, useTask } from "@/components/requests";
import { Time } from "@/components/time";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Popover,
  PopoverContent,
  PopoverDescription,
  PopoverHeader,
  PopoverTitle,
  PopoverTrigger,
} from "@/components/ui/popover";
import { Switch } from "@/components/ui/switch";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { copyWithToast } from "@/lib/clipboard";
import { shellWord } from "@/lib/commands";

const TOKEN_LIFETIME_SECS = 7200;

/** How to debug a failed CI job, for those who may: a token for a coding agent, and a VM to work in. */
export function JobDebugControls({ projectPath, jobId, status }: {
  projectPath: string;
  jobId: number | null | undefined;
  status: string;
}) {
  const isFailure = status === "failed" || status === "timed_out" || status === "error";
  if (!jobId || !isFailure) return null;
  // The token and the VM belong to one job.
  return <FailedJobControls key={`${projectPath}#${jobId}`} projectPath={projectPath} jobId={jobId} />;
}

function FailedJobControls({ projectPath, jobId }: { projectPath: string; jobId: number }) {
  const [popoverOpen, setPopoverOpen] = React.useState(false);
  const [workbenchOpen, setWorkbenchOpen] = React.useState(false);
  const { data, error, reload } = useLoad(() => jobDebugInfo(projectPath, jobId), [projectPath, jobId], {
    refreshOn: [popoverOpen],
  });
  const info = data?.details;

  // Nothing for those who would be refused.
  if (!info) return null;
  return (
    <div className="flex flex-wrap items-center gap-1.5">
      <AgentPopover
        projectPath={projectPath}
        jobId={jobId}
        info={info}
        loadError={error}
        reload={reload}
        open={popoverOpen}
        onOpenChange={setPopoverOpen}
      />
      {info.vmUnavailable === null && (
        <>
          <Button size="sm" variant="secondary" onClick={() => setWorkbenchOpen(true)}>
            Open Debug VM
          </Button>
          <DebugWorkbench
            projectPath={projectPath}
            jobId={jobId}
            open={workbenchOpen}
            onOpenChange={setWorkbenchOpen}
          />
        </>
      )}
    </div>
  );
}

/** What a coding agent needs to connect with `token`, as text to copy. `name` is what the toast calls it. */
function snippetsFor(projectPath: string, jobId: number, info: JobDebugDetails, token: string) {
  const origin = info.serverOrigin;
  const project = shellWord(`${origin}/${projectPath}`);
  const prompt = [
    `Debug failed Shelter CI job #${jobId} in project ${projectPath}.`,
    `Server: ${origin}`,
    `Job-scoped debug token (2h, airgapped VM, no secrets): ${token}`,
    ``,
    `1. Inspect failure context: SHELTER_DEBUG_TOKEN=${token} shl ci inspect ${jobId} --project ${project} --json`,
    `2. Start debug VM: SHELTER_DEBUG_TOKEN=${token} shl ci debug start ${jobId} --project ${project} --json`,
    info.effectDryRun
      ? `3. Edit files under /workspace, run the effect there with \`shl ci debug exec <sid> -- <effect_command>\` (the answer of step 2 has it; there is no network), then promote via \`shl ci debug promote <sid>\`, which runs it as a dry run.`
      : `3. Edit files under /workspace, verify offline with \`shl ci debug rebuild <sid>\`, then promote via \`shl ci debug promote <sid>\`.`,
    `Or connect via MCP at ${origin}/api/v1/mcp with Authorization: Bearer ${token}.`,
  ];
  const cli = [
    `export SHELTER_DEBUG_TOKEN="${token}"`,
    `shl ci inspect ${jobId} --project ${project}`,
    `shl ci debug start ${jobId} --project ${project}`,
  ];
  const mcp = {
    mcpServers: {
      shelter: { type: "http", url: `${origin}/api/v1/mcp`, headers: { Authorization: `Bearer ${token}` } },
    },
  };
  return [
    { tab: "Prompt", copy: "Copy prompt", name: "the prompt", text: prompt.join("\n") },
    { tab: "CLI", copy: "Copy CLI", name: "the CLI snippet", text: cli.join("\n") },
    { tab: "MCP", copy: "Copy MCP", name: "the MCP snippet", text: JSON.stringify(mcp, null, 2) },
  ];
}

/** Mints and revokes the debug tokens of a job, and shows how an agent uses one. */
function AgentPopover({ projectPath, jobId, info, loadError, reload, open, onOpenChange }: {
  projectPath: string;
  jobId: number;
  info: JobDebugDetails;
  loadError: string | null;
  reload: () => void;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const [label, setLabel] = React.useState("coding-agent");
  const [allowPromote, setAllowPromote] = React.useState(true);
  const [minted, setMinted] = React.useState<CreatedDebugToken | null>(null);
  const [tab, setTab] = React.useState("Prompt");
  const { busy, running, error: taskError, run, clearError } = useTask();
  const error = taskError ?? loadError;
  const snippets = snippetsFor(projectPath, jobId, info, minted?.token ?? "<mint-a-token-above>");
  const shown = snippets.find((snippet) => snippet.tab === tab) ?? snippets[0];

  const mint = () =>
    run(async () => {
      setMinted(await mintJobDebugToken(projectPath, jobId, label.trim() || "coding-agent", TOKEN_LIFETIME_SECS, allowPromote));
      reload();
    }, "mint");
  const revoke = (id: string) =>
    run(async () => {
      await revokeJobDebugToken(projectPath, jobId, id);
      if (minted?.id === id) setMinted(null);
      reload();
    }, id);

  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        clearError();
        onOpenChange(next);
      }}
    >
      <PopoverTrigger render={<Button size="sm" variant="secondary">Debug with Agent</Button>} />
      <PopoverContent align="end" className="w-[460px] max-w-[92vw]">
        <PopoverHeader>
          <PopoverTitle>Debug CI job #{jobId} with an Agent</PopoverTitle>
          <PopoverDescription>
            Mint a job-scoped <code className="font-mono">shld_</code> token for an airgapped,
            secret-free debug VM.
          </PopoverDescription>
        </PopoverHeader>

        {error && (
          <Alert tone="danger">
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        )}

        <div className="flex flex-col gap-3">
          <div className="flex flex-wrap items-center gap-1.5">
            {info.vmUnavailable === null && (
              <Badge size="sm" tone={info.snapshotAvailable ? "success" : "neutral"}>
                {info.snapshotAvailable ? "Instant snapshot ready" : "Boots from the commit"}
              </Badge>
            )}
            <Badge size="sm" tone="outline">
              Network: none
            </Badge>
            {info.effectDryRun && (
              <Badge size="sm" tone="warning">
                Effect dry-run only
              </Badge>
            )}
          </div>

          {info.vmUnavailable !== null && (
            <p className="text-caption text-muted-foreground">
              {info.vmUnavailable}. A token still reads the log and the failed derivations.
            </p>
          )}

          {info.buildDirs.length > 0 && (
            <div className="rounded-md border bg-card-muted px-2.5 py-1.5">
              <p className="text-caption font-semibold text-foreground">
                Preserved build dirs ({info.buildDirs.length})
              </p>
              <ul className="mt-1 space-y-0.5 font-mono text-[11px] text-muted-foreground">
                {info.buildDirs.map((dir) => (
                  <li key={dir} className="truncate">
                    {dir}
                  </li>
                ))}
              </ul>
            </div>
          )}

          <div className="grid gap-2 rounded-md border p-2.5">
            <div className="flex items-center gap-2">
              <Input
                value={label}
                onChange={(e) => setLabel(e.target.value)}
                aria-label="Name of the token"
                placeholder="Agent label (e.g. claude-code)"
                className="h-8 text-caption"
              />
              <Button size="sm" disabled={busy} onClick={() => void mint()}>
                {running.has("mint") ? "Minting…" : "Mint 2h token"}
              </Button>
            </div>
            <label className="flex items-center justify-between gap-2 text-caption text-muted-foreground">
              <span>Allow promoting /workspace fixes to a Scratch Run</span>
              <Switch checked={allowPromote} onCheckedChange={setAllowPromote} />
            </label>
          </div>

          {minted && (
            <Alert tone="success">
              <AlertTitle>Token minted (shown once)</AlertTitle>
              <AlertDescription className="flex items-center justify-between gap-2">
                <code className="truncate font-mono text-[11px]">{minted.token}</code>
                <Button size="sm" variant="ghost" onClick={() => copyWithToast(minted.token, "Copied shld_ token")}>
                  Copy
                </Button>
              </AlertDescription>
            </Alert>
          )}

          <Tabs value={tab} onValueChange={setTab} className="gap-2">
            <div className="flex items-center justify-between gap-2">
              <TabsList variant="segmented">
                {snippets.map((snippet) => (
                  <TabsTrigger key={snippet.tab} value={snippet.tab}>{snippet.tab}</TabsTrigger>
                ))}
              </TabsList>
              <Button size="sm" variant="secondary" onClick={() => copyWithToast(shown.text, `Copied ${shown.name}`)}>
                {shown.copy}
              </Button>
            </div>
            {snippets.map((snippet) => (
              <TabsContent key={snippet.tab} value={snippet.tab}>
                <pre className="max-h-40 overflow-auto rounded-md border bg-card-muted p-2 font-mono text-[11px] whitespace-pre-wrap break-all">
                  {snippet.text}
                </pre>
              </TabsContent>
            ))}
          </Tabs>

          {info.activeTokens.length > 0 && (
            <div className="flex flex-col gap-1.5">
              <p className="text-caption font-semibold text-foreground">
                Active job tokens ({info.activeTokens.length})
              </p>
              <ul className="divide-y divide-border rounded-md border">
                {info.activeTokens.map((token) => (
                  <li key={token.id} className="flex items-center justify-between gap-2 px-2.5 py-1.5 text-caption">
                    <div className="min-w-0">
                      <span className="font-mono font-medium text-foreground">{token.label || token.id}</span>
                      <span className="ms-1.5 text-muted-foreground">
                        <Time value={token.expiresAt} prefix="expires" />
                      </span>
                    </div>
                    <Button size="sm" variant="destructive" disabled={busy} onClick={() => void revoke(token.id)}>
                      Revoke
                    </Button>
                  </li>
                ))}
              </ul>
            </div>
          )}
        </div>
      </PopoverContent>
    </Popover>
  );
}
