"use client";

import * as React from "react";
import { Badge, BadgeDot } from "@/components/ui/badge";

/**
 * Lazy-loaded Ghostty (`ghostty-web` / `libghostty-vt` WASM) terminal bound to a Shelter debug VM
 * WebSocket TTY (`WS /api/v1/projects/{owner}/{project}/ci/jobs/{jobId}/debug-sessions/{sessionId}/tty`).
 */
export function DebugTerminalPane({
  projectPath,
  jobId,
  sessionId,
  drvEnv,
}: {
  projectPath: string;
  jobId: number;
  sessionId: string;
  drvEnv: string | null;
}) {
  const containerRef = React.useRef<HTMLDivElement | null>(null);
  const [status, setStatus] = React.useState<"connecting" | "connected" | "closed" | "error">("connecting");
  const [statusDetail, setStatusDetail] = React.useState<string | null>(null);

  React.useEffect(() => {
    let disposed = false;
    let ws: WebSocket | null = null;
    let termDispose: (() => void) | null = null;

    setStatus("connecting");
    setStatusDetail(null);

    void (async () => {
      try {
        const { init, Terminal, FitAddon } = await import("ghostty-web");
        await init();
        if (disposed || !containerRef.current) return;

        const term = new Terminal({
          cursorBlink: true,
          fontFamily: "var(--font-mono, ui-monospace, SFMono-Regular, Menlo, monospace)",
          fontSize: 13,
          scrollback: 10_000,
          theme: {
            background: "#121116",
            foreground: "#ecebf0",
            cursor: "#e0b0ff",
          },
        });
        const fitAddon = new FitAddon();
        term.loadAddon(fitAddon);
        term.open(containerRef.current);
        fitAddon.fit();
        fitAddon.observeResize();

        const cols = Math.max(20, term.cols || 100);
        const rows = Math.max(5, term.rows || 28);
        const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
        const qs = new URLSearchParams({ cols: String(cols), rows: String(rows) });
        if (drvEnv) qs.set("drv_env", drvEnv);
        const wsUrl = `${proto}//${window.location.host}/api/v1/projects/${projectPath}/ci/jobs/${jobId}/debug-sessions/${encodeURIComponent(sessionId)}/tty?${qs.toString()}`;

        ws = new WebSocket(wsUrl);
        ws.onopen = () => {
          if (disposed) return;
          setStatus("connected");
          term.focus();
        };
        ws.onmessage = (event) => {
          if (disposed) return;
          try {
            const msg = JSON.parse(String(event.data)) as {
              type?: string;
              data?: string;
              code?: number | null;
              signal?: number | null;
              message?: string;
            };
            if (msg.type === "stdout" && typeof msg.data === "string") {
              term.write(msg.data);
            } else if (msg.type === "exit") {
              setStatus("closed");
              setStatusDetail(
                msg.code !== null && msg.code !== undefined
                  ? `Shell exited with status ${msg.code}`
                  : "Shell ended",
              );
              term.writeln("\r\n[debug shell exited]");
            } else if (msg.type === "error") {
              setStatus("error");
              setStatusDetail(msg.message ?? "Debug terminal error");
              term.writeln(`\r\n[error: ${msg.message ?? "unknown"}]`);
            }
          } catch {
            term.write(String(event.data));
          }
        };
        ws.onerror = () => {
          if (disposed) return;
          setStatus("error");
          setStatusDetail("WebSocket connection failed");
        };
        ws.onclose = () => {
          if (disposed) return;
          setStatus((prev) => (prev === "error" ? prev : "closed"));
        };

        const dataSub = term.onData((data) => {
          if (ws && ws.readyState === WebSocket.OPEN) {
            ws.send(JSON.stringify({ type: "stdin", data }));
          }
        });

        const resizeSub = term.onResize(({ cols: nextCols, rows: nextRows }) => {
          if (ws && ws.readyState === WebSocket.OPEN) {
            ws.send(
              JSON.stringify({
                type: "resize",
                cols: Math.max(20, nextCols),
                rows: Math.max(5, nextRows),
              }),
            );
          }
        });

        termDispose = () => {
          dataSub.dispose();
          resizeSub.dispose();
          fitAddon.dispose();
          term.dispose();
        };
      } catch (err) {
        if (!disposed) {
          setStatus("error");
          setStatusDetail(err instanceof Error ? err.message : "Failed to load Ghostty terminal");
        }
      }
    })();

    return () => {
      disposed = true;
      if (ws && ws.readyState <= WebSocket.OPEN) {
        ws.close();
      }
      termDispose?.();
    };
  }, [projectPath, jobId, sessionId, drvEnv]);

  return (
    <div className="flex min-h-[380px] min-w-0 flex-1 flex-col overflow-hidden rounded-md border bg-[#121116]">
      <div className="flex items-center justify-between gap-2 border-b border-white/10 px-3 py-1.5 text-caption text-white/80">
        <span className="truncate font-mono">
          {drvEnv ? `drv env: ${drvEnv}` : "/workspace"}
        </span>
        <div className="flex items-center gap-1.5">
          <Badge size="sm" tone="outline" className="border-white/15 text-white/70">
            ghostty
          </Badge>
          <Badge
            size="sm"
            tone={
              status === "connected"
                ? "success"
                : status === "connecting"
                  ? "warning"
                  : status === "error"
                    ? "danger"
                    : "neutral"
            }
          >
            {status === "connecting" && <BadgeDot pulse />}
            {status}
          </Badge>
        </div>
      </div>
      <div ref={containerRef} className="min-h-[340px] w-full flex-1 p-2" />
      {statusDetail && (
        <p className="border-t border-white/10 px-3 py-1 font-mono text-caption text-white/70">
          {statusDetail}
        </p>
      )}
    </div>
  );
}

export default DebugTerminalPane;
