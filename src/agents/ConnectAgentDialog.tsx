import { useEffect, useRef, useState } from "react";
import { copyText } from "../services/clipboard";
import { errorMessage } from "../services/error-message";
import type { McpConnectionInfo, WorkspaceGateway } from "../services/workspace-gateway";
import {
  formatAgentSelfConnectPrompt,
  formatCliCommands,
  formatCodexToml,
  formatMcpServersJson,
  formatVsCodeJson,
  hostConfigPathHint,
  type McpHostTab,
} from "./mcp-config";
import { RemoteInboxPanel } from "./RemoteInboxPanel";
import "./connect-agent-dialog.css";

export type AgentDialogMode = "local" | "inbox";

export interface ConnectAgentDialogProps {
  gateway: WorkspaceGateway;
  onClose: () => void;
  initialMode?: AgentDialogMode;
}

const HOST_TABS: ReadonlyArray<{ id: McpHostTab; label: string }> = [
  { id: "json", label: "Claude / Cursor" },
  { id: "cli", label: "Claude Code / Codex" },
  { id: "toml", label: "Codex TOML" },
  { id: "vscode", label: "VS Code" },
];

function snippetForTab(tab: McpHostTab, info: McpConnectionInfo): string {
  switch (tab) {
    case "json":
      return formatMcpServersJson(info);
    case "cli":
      return formatCliCommands(info);
    case "toml":
      return formatCodexToml(info);
    case "vscode":
      return formatVsCodeJson(info);
  }
}

/**
 * Dialog for connecting local AI agents (Claude Desktop, Claude Code, Codex,
 * Cursor, Windsurf, VS Code) to this installation's built-in stdio MCP server
 * (`myspace --mcp`), resolved live from `current_exe()`.
 */
export function ConnectAgentDialog({
  gateway,
  onClose,
  initialMode = "local",
}: ConnectAgentDialogProps) {
  const [mode, setMode] = useState<AgentDialogMode>(initialMode);
  const [info, setInfo] = useState<McpConnectionInfo | null>(null);
  const [tab, setTab] = useState<McpHostTab>("json");
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    let cancelled = false;
    gateway.getMcpConnectionInfo().then(
      (resolved) => {
        if (!cancelled) setInfo(resolved);
      },
      (e) => {
        if (!cancelled) setError(errorMessage(e));
      },
    );
    return () => {
      cancelled = true;
    };
  }, [gateway]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [onClose]);

  useEffect(() => {
    return () => {
      if (timerRef.current) clearTimeout(timerRef.current);
    };
  }, []);

  const handleCopy = async (key: string, text: string) => {
    setError(null);
    try {
      await copyText(text);
      setCopiedKey(key);
      if (timerRef.current) clearTimeout(timerRef.current);
      timerRef.current = setTimeout(() => {
        setCopiedKey((current) => (current === key ? null : current));
      }, 1800);
    } catch (e) {
      setError(errorMessage(e));
    }
  };

  const snippet = info ? snippetForTab(tab, info) : "";
  const prompt = info ? formatAgentSelfConnectPrompt(info) : "";

  return (
    <div
      className="connect-agent-dialog"
      role="dialog"
      aria-label="Connect Agent"
      data-testid="connect-agent-dialog"
    >
      <div className="connect-agent-dialog__header">
        <h2 className="connect-agent-dialog__title">Connect Agent (MCP)</h2>
        <button
          type="button"
          className="connect-agent-dialog__close"
          aria-label="Close"
          onClick={onClose}
        >
          ×
        </button>
      </div>

      <div className="connect-agent-dialog__modes" role="tablist" aria-label="Agent connection mode">
        <button
          type="button"
          role="tab"
          aria-selected={mode === "local"}
          data-testid="agents-mode-local"
          className={
            mode === "local"
              ? "connect-agent-dialog__mode connect-agent-dialog__mode--active"
              : "connect-agent-dialog__mode"
          }
          onClick={() => setMode("local")}
        >
          Local MCP (stdio)
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={mode === "inbox"}
          data-testid="agents-mode-inbox"
          className={
            mode === "inbox"
              ? "connect-agent-dialog__mode connect-agent-dialog__mode--active"
              : "connect-agent-dialog__mode"
          }
          onClick={() => setMode("inbox")}
        >
          Remote Inbox (Cloud &amp; Telegram)
        </button>
      </div>

      {mode === "inbox" ? (
        <RemoteInboxPanel gateway={gateway} />
      ) : (
        <>
          <section className="connect-agent-dialog__section" aria-label="Quick setup prompt">
            <h3 className="connect-agent-dialog__heading">1-step prompt for coding agents</h3>
            <p className="connect-agent-dialog__hint">
              Paste into Claude Code, Codex, or Cursor — the agent will add MySpace to its own MCP
              config using this app&apos;s exact path.
            </p>
            <button
              type="button"
              className="connect-agent-dialog__button connect-agent-dialog__button--primary"
              data-testid="copy-agent-prompt"
              disabled={!info}
              onClick={() => void handleCopy("prompt", prompt)}
            >
              {copiedKey === "prompt" ? "Copied prompt" : "Copy prompt for agent"}
            </button>
          </section>

          <section className="connect-agent-dialog__section" aria-label="Manual configuration">
            <div className="connect-agent-dialog__row-between">
              <h3 className="connect-agent-dialog__heading">Manual host config</h3>
              <button
                type="button"
                className="connect-agent-dialog__button"
                data-testid="copy-mcp-snippet"
                disabled={!info}
                onClick={() => void handleCopy(`tab:${tab}`, snippet)}
              >
                {copiedKey === `tab:${tab}` ? "Copied" : "Copy config"}
              </button>
            </div>

            <div className="connect-agent-dialog__tabs" role="tablist" aria-label="Agent host format">
              {HOST_TABS.map((item) => {
                const active = item.id === tab;
                return (
                  <button
                    key={item.id}
                    type="button"
                    role="tab"
                    aria-selected={active}
                    data-testid={`mcp-tab-${item.id}`}
                    className={
                      active
                        ? "connect-agent-dialog__tab connect-agent-dialog__tab--active"
                        : "connect-agent-dialog__tab"
                    }
                    onClick={() => setTab(item.id)}
                  >
                    {item.label}
                  </button>
                );
              })}
            </div>

            <pre className="connect-agent-dialog__code" data-testid="mcp-config-snippet">
              <code>{info ? snippet : "Loading…"}</code>
            </pre>

            {info && (
              <p className="connect-agent-dialog__hint" data-testid="mcp-config-hint">
                {hostConfigPathHint(tab, info.platform)}
              </p>
            )}
          </section>

          <section className="connect-agent-dialog__section" aria-label="Executable path">
            <h3 className="connect-agent-dialog__heading">App executable</h3>
            <div className="connect-agent-dialog__path-row">
              <code className="connect-agent-dialog__path" data-testid="mcp-binary-path">
                {info?.command ?? "…"}
              </code>
              <button
                type="button"
                className="connect-agent-dialog__button"
                data-testid="copy-mcp-binary"
                disabled={!info}
                onClick={() => info && void handleCopy("binary", info.command)}
              >
                {copiedKey === "binary" ? "Copied" : "Copy path"}
              </button>
            </div>
          </section>

          {error && (
            <p className="connect-agent-dialog__error" data-testid="connect-agent-error">
              {error}
            </p>
          )}
        </>
      )}
    </div>
  );
}
