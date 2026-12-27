"use client";

import * as React from "react";
import { Badge, BadgeDot } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";

type Status = "connecting" | "connected" | "closed" | "error";

const STATUS_TONE = {
  connecting: "warning",
  connected: "success",
  closed: "neutral",
  error: "danger",
} as const;

/** What the server sends: output of the shell, its end, or why the terminal ends without it. */
type ServerFrame =
  | { type: "stdout"; data: string }
  | { type: "exit"; code: number | null; signal: number | null }
  | { type: "error"; message: string };

const FONT_SIZE = 13;

/**
 * Lazy-loaded Ghostty (`ghostty-web` / `libghostty-vt` WASM) terminal bound to a Shelter debug VM
 * WebSocket TTY (`WS /api/v1/projects/{owner}/{project}/ci/jobs/{jobId}/debug-sessions/{sessionId}/tty`).
 * Each new `epoch` starts another shell, for a VM that was rewound.
 */
export function DebugTerminalPane({
  projectPath,
  jobId,
  sessionId,
  drvEnv,
  epoch,
}: {
  projectPath: string;
  jobId: number;
  sessionId: string;
  drvEnv: string | null;
  epoch: number;
}) {
  const containerRef = React.useRef<HTMLDivElement | null>(null);
  const reconnectRef = React.useRef<HTMLButtonElement | null>(null);
  const helpId = React.useId();
  const [status, setStatus] = React.useState<Status>("connecting");
  const [statusDetail, setStatusDetail] = React.useState<string | null>(null);
  const [attempt, setAttempt] = React.useState(0);

  React.useEffect(() => {
    let disposed = false;
    let ws: WebSocket | null = null;
    let termDispose: (() => void) | null = null;

    setStatus("connecting");
    setStatusDetail(null);

    void (async () => {
      try {
        const { Ghostty, Terminal, FitAddon } = await import("ghostty-web");
        // Not the shared instance of `init`: there a new terminal shows what the one before it left in
        // memory.
        const ghostty = await Ghostty.load();
        const container = containerRef.current;
        if (disposed || !container) return;
        // The terminal draws on a canvas, which knows neither CSS variables nor fonts that are yet
        // to load.
        const fontFamily = getComputedStyle(container).fontFamily;
        await document.fonts.load(`${FONT_SIZE}px ${fontFamily}`).catch(() => []);
        if (disposed) return;

        const term = new Terminal({
          ghostty,
          cursorBlink: true,
          fontFamily,
          fontSize: FONT_SIZE,
          scrollback: 10_000,
          theme: {
            background: "#121116",
            foreground: "#ecebf0",
            cursor: "#e0b0ff",
          },
        });
        const fitAddon = new FitAddon();
        term.loadAddon(fitAddon);
        term.open(container);
        fitAddon.fit();
        fitAddon.observeResize();
        // The scrollbar covers the last columns, which ghostty-web doesn't draw again once it is gone.
        const { renderer } = term;
        if (renderer) {
          const render = renderer.render.bind(renderer);
          let covered = false;
          renderer.render = (buffer, forceAll, viewportY, scrollback, opacity = 1) => {
            render(buffer, forceAll || (covered && opacity === 0), viewportY, scrollback, opacity);
            covered = opacity > 0;
          };
        }
        // The shell gets every other key, Tab among them.
        term.attachCustomKeyEventHandler((event) => {
          if (event.key !== "F6" || event.type !== "keydown") return false;
          reconnectRef.current?.focus();
          return true;
        });

        const cols = Math.max(20, term.cols || 100);
        const rows = Math.max(5, term.rows || 28);
        const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
        const qs = new URLSearchParams({ cols: String(cols), rows: String(rows) });
        if (drvEnv) qs.set("drv_env", drvEnv);
        const wsUrl = `${proto}//${window.location.host}/api/v1/projects/${projectPath}/ci/jobs/${jobId}/debug-sessions/${encodeURIComponent(sessionId)}/tty?${qs.toString()}`;

        const socket = new WebSocket(wsUrl);
        ws = socket;
        socket.onopen = () => {
          if (disposed) return;
          setStatus("connected");
          term.focus();
        };
        socket.onmessage = (event) => {
          if (disposed) return;
          const frame = JSON.parse(String(event.data)) as ServerFrame;
          if (frame.type === "stdout") {
            term.write(frame.data);
          } else if (frame.type === "exit") {
            setStatus("closed");
            setStatusDetail(
              frame.code === null ? "The shell was killed." : `The shell exited with status ${frame.code}.`,
            );
          } else {
            setStatus("error");
            setStatusDetail(frame.message);
          }
        };
        // An error always comes with a close, and neither says more.
        socket.onclose = () => {
          if (disposed) return;
          setStatus((prev) => (prev === "connected" || prev === "connecting" ? "error" : prev));
          setStatusDetail((prev) => prev ?? "The connection to the terminal was lost.");
        };

        const send = (frame: object) => {
          if (socket.readyState === WebSocket.OPEN) socket.send(JSON.stringify(frame));
        };
        const dataSub = term.onData((data) => send({ type: "stdin", data }));
        const resizeSub = term.onResize(({ cols: nextCols, rows: nextRows }) =>
          send({ type: "resize", cols: Math.max(20, nextCols), rows: Math.max(5, nextRows) }),
        );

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
  }, [projectPath, jobId, sessionId, drvEnv, epoch, attempt]);

  return (
    <div className="flex min-h-[380px] min-w-0 flex-1 flex-col overflow-hidden rounded-md border bg-[#121116]">
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-white/10 px-3 py-1.5 text-caption text-white/80">
        <span className="truncate font-mono">
          {drvEnv ? `drv env: ${drvEnv}` : "/workspace"}
        </span>
        <div className="flex items-center gap-1.5">
          <span id={helpId} className="text-white/70">
            F6 leaves the terminal
          </span>
          <Badge size="sm" tone={STATUS_TONE[status]} role="status">
            {status === "connecting" && <BadgeDot pulse />}
            {status}
          </Badge>
          <Button
            ref={reconnectRef}
            type="button"
            size="sm"
            variant="secondary"
            onClick={() => setAttempt((count) => count + 1)}
          >
            {status === "closed" || status === "error" ? "Reconnect" : "New shell"}
          </Button>
        </div>
      </div>
      <div
        ref={containerRef}
        role="group"
        aria-label="Terminal of the debug VM"
        aria-describedby={helpId}
        className="min-h-[340px] w-full flex-1 p-2 font-mono"
      />
      {statusDetail && (
        <p role="status" className="border-t border-white/10 px-3 py-1 font-mono text-caption text-white/70">
          {statusDetail}
        </p>
      )}
    </div>
  );
}

export default DebugTerminalPane;
