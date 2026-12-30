import { useEffect, useState } from "react";
import { errorMessage } from "../services/error-message";
import type {
  BoardSummary,
  InboxPlacementMode,
  InboxState,
  RelayStatusDto,
  WorkspaceGateway,
} from "../services/workspace-gateway";

export interface RemoteInboxPanelProps {
  gateway: WorkspaceGateway;
}

function formatMegabytes(bytes: number): string {
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function formatTime(millis: number | null): string {
  if (!millis) return "Never";
  const d = new Date(millis);
  if (Number.isNaN(d.getTime())) return "Never";
  return d.toLocaleTimeString(undefined, {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

function needsAllowHttpToggle(url: string, allowInsecureHttp: boolean): boolean {
  if (allowInsecureHttp) return true;
  const trimmed = url.trim().toLowerCase();
  if (!trimmed.startsWith("http://")) return false;
  try {
    const parsed = new URL(trimmed);
    const host = parsed.hostname;
    if (
      host === "localhost" ||
      host.startsWith("127.") ||
      host === "::1" ||
      host === "[::1]" ||
      host.startsWith("10.") ||
      host.startsWith("192.168.") ||
      /^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(host) ||
      /^172\.(1[6-9]|2\d|3[01])\./.test(host)
    ) {
      return false;
    }
    return true;
  } catch {
    return true;
  }
}

/**
 * Configuration and live drain status panel for the Remote Network Inbox
 * (`ADR-0014`: HTTP transit queue on the user's VPS + Telegram bot bridge).
 */
export function RemoteInboxPanel({ gateway }: RemoteInboxPanelProps) {
  const [state, setState] = useState<InboxState | null>(null);
  const [boards, setBoards] = useState<BoardSummary[]>([]);
  const [enabled, setEnabled] = useState(false);
  const [relayUrl, setRelayUrl] = useState("");
  const [tokenDraft, setTokenDraft] = useState("");
  const [clearStoredToken, setClearStoredToken] = useState(false);
  const [targetBoardId, setTargetBoardId] = useState<string>("");
  const [placement, setPlacement] = useState<InboxPlacementMode>("canvas");
  const [allowInsecureHttp, setAllowInsecureHttp] = useState(false);

  const [busyAction, setBusyAction] = useState<"save" | "test" | "pull" | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [testResult, setTestResult] = useState<RelayStatusDto | null>(null);

  useEffect(() => {
    let cancelled = false;
    Promise.all([gateway.getInboxState(), gateway.listBoards()]).then(
      ([loaded, boardList]) => {
        if (cancelled) return;
        setState(loaded);
        setBoards(boardList);
        setEnabled(loaded.enabled);
        setRelayUrl(loaded.relayUrl);
        setTargetBoardId(loaded.targetBoardId ?? "");
        setPlacement(loaded.placement);
        setAllowInsecureHttp(loaded.allowInsecureHttp);
      },
      (e) => {
        if (!cancelled) setError(errorMessage(e));
      },
    );

    let unlisten: (() => void) | null = null;
    void gateway.onInboxState((next) => {
      if (!cancelled) setState(next);
    }).then((fn) => {
      if (cancelled) fn();
      else unlisten = fn;
    });

    return () => {
      cancelled = true;
      if (unlisten) unlisten();
    };
  }, [gateway]);

  const resolveTokenInput = (): string | null | undefined => {
    if (tokenDraft.trim().length > 0) return tokenDraft.trim();
    if (clearStoredToken) return "";
    return undefined;
  };

  const handleTest = async () => {
    setBusyAction("test");
    setError(null);
    setNotice(null);
    try {
      const status = await gateway.testInboxConnection({
        relayUrl,
        pullToken: tokenDraft.trim().length > 0 ? tokenDraft.trim() : null,
        allowInsecureHttp,
      });
      setTestResult(status);
      const tgLabel = status.telegramEnabled ? " · Telegram bot active" : "";
      setNotice(
        `Connected — ${status.pendingCount} queued (${formatMegabytes(status.usedBytes)} / ${formatMegabytes(status.maxBytes)})${tgLabel}`,
      );
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSave = async () => {
    setBusyAction("save");
    setError(null);
    setNotice(null);
    try {
      const next = await gateway.saveInboxSettings({
        enabled,
        relayUrl,
        pullToken: resolveTokenInput(),
        targetBoardId: targetBoardId || null,
        placement,
        allowInsecureHttp,
      });
      setState(next);
      setTokenDraft("");
      setClearStoredToken(false);
      setNotice(next.enabled ? "Saved — Remote Inbox is active." : "Saved — Remote Inbox is paused.");
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusyAction(null);
    }
  };

  const handlePullNow = async () => {
    setBusyAction("pull");
    setError(null);
    setNotice(null);
    try {
      const report = await gateway.pullInboxNow();
      setState(report.state);
      setNotice(
        report.pulledCount > 0
          ? `Pulled ${report.pulledCount} item${report.pulledCount === 1 ? "" : "s"} into MySpace.`
          : "Inbox is empty — nothing new to pull.",
      );
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusyAction(null);
    }
  };

  const showHttpToggle = needsAllowHttpToggle(relayUrl, allowInsecureHttp);
  const hasSavedToken = Boolean(state?.hasToken) && !clearStoredToken;

  return (
    <div className="remote-inbox-panel" data-testid="remote-inbox-panel">
      <section className="connect-agent-dialog__section" aria-label="Remote Inbox connection">
        <div className="connect-agent-dialog__row-between">
          <h3 className="connect-agent-dialog__heading">Cloud &amp; Telegram Relay</h3>
          <label className="remote-inbox__toggle">
            <input
              type="checkbox"
              data-testid="inbox-enabled-toggle"
              checked={enabled}
              onChange={(e) => setEnabled(e.target.checked)}
            />
            <span>{enabled ? "Enabled" : "Disabled"}</span>
          </label>
        </div>
        <p className="connect-agent-dialog__hint">
          Drains notes, links, images, and files sent by cloud/VPS agents (Hermes, ChatGPT) or
          forwarded to your Telegram bot while this computer was asleep.
        </p>

        <label className="remote-inbox__field">
          <span className="remote-inbox__label">Relay URL</span>
          <input
            type="url"
            className="remote-inbox__input"
            data-testid="inbox-relay-url"
            placeholder="https://inbox.example.com or http://100.x.y.z:8787"
            value={relayUrl}
            onChange={(e) => setRelayUrl(e.target.value)}
          />
        </label>

        {showHttpToggle && (
          <label className="remote-inbox__checkbox">
            <input
              type="checkbox"
              data-testid="inbox-allow-http"
              checked={allowInsecureHttp}
              onChange={(e) => setAllowInsecureHttp(e.target.checked)}
            />
            <span>Allow unencrypted HTTP for this host (prefer HTTPS or Tailscale)</span>
          </label>
        )}

        <label className="remote-inbox__field">
          <div className="connect-agent-dialog__row-between">
            <span className="remote-inbox__label">Pull Token</span>
            {hasSavedToken && (
              <span className="remote-inbox__badge" data-testid="inbox-token-saved">
                Saved in Keychain / DPAPI
              </span>
            )}
          </div>
          <div className="connect-agent-dialog__path-row">
            <input
              type="password"
              className="remote-inbox__input"
              data-testid="inbox-pull-token"
              placeholder={
                hasSavedToken
                  ? "•••••••••••• (leave blank to keep stored token)"
                  : "Paste MYSPACE_INBOX_PULL_TOKEN"
              }
              value={tokenDraft}
              onChange={(e) => {
                setTokenDraft(e.target.value);
                if (e.target.value) setClearStoredToken(false);
              }}
            />
            {hasSavedToken && (
              <button
                type="button"
                className="connect-agent-dialog__button"
                data-testid="inbox-clear-token"
                onClick={() => {
                  setTokenDraft("");
                  setClearStoredToken(true);
                }}
              >
                Clear
              </button>
            )}
          </div>
        </label>
      </section>

      <section className="connect-agent-dialog__section" aria-label="Destination settings">
        <h3 className="connect-agent-dialog__heading">Default Destination</h3>
        <div className="remote-inbox__grid">
          <label className="remote-inbox__field">
            <span className="remote-inbox__label">Target board</span>
            <select
              className="remote-inbox__select"
              data-testid="inbox-target-board"
              value={targetBoardId}
              onChange={(e) => setTargetBoardId(e.target.value)}
            >
              <option value="">Inbox (auto-create under Home)</option>
              {boards.map((b) => (
                <option key={b.id} value={b.id}>
                  {b.title || "(untitled)"}
                </option>
              ))}
            </select>
          </label>

          <label className="remote-inbox__field">
            <span className="remote-inbox__label">Placement</span>
            <select
              className="remote-inbox__select"
              data-testid="inbox-placement"
              value={placement}
              onChange={(e) => setPlacement(e.target.value as InboxPlacementMode)}
            >
              <option value="canvas">On canvas (grid)</option>
              <option value="unsorted">Unsorted panel</option>
            </select>
          </label>
        </div>
      </section>

      <section className="connect-agent-dialog__section" aria-label="Inbox status and actions">
        <div className="remote-inbox__actions">
          <button
            type="button"
            className="connect-agent-dialog__button"
            data-testid="inbox-test-btn"
            disabled={busyAction !== null || !relayUrl.trim()}
            onClick={() => void handleTest()}
          >
            {busyAction === "test" ? "Testing…" : "Test connection"}
          </button>
          <button
            type="button"
            className="connect-agent-dialog__button connect-agent-dialog__button--primary"
            data-testid="inbox-save-btn"
            disabled={busyAction !== null}
            onClick={() => void handleSave()}
          >
            {busyAction === "save" ? "Saving…" : "Save"}
          </button>
          <button
            type="button"
            className="connect-agent-dialog__button"
            data-testid="inbox-pull-now-btn"
            disabled={
              busyAction !== null ||
              Boolean(state?.pulling) ||
              !state?.relayUrl ||
              !state?.hasToken
            }
            onClick={() => void handlePullNow()}
          >
            {busyAction === "pull" || state?.pulling ? "Pulling…" : "Pull now"}
          </button>
        </div>

        {state && (
          <div className="remote-inbox__status" data-testid="inbox-status-summary">
            <span>Last check: {formatTime(state.lastPullAt)}</span>
            <span>Received: {state.totalPulledCount}</span>
            {(state.pendingOnRelay ?? testResult?.pendingCount) !== undefined &&
              (state.pendingOnRelay ?? testResult?.pendingCount) !== null && (
                <span>Queued on relay: {state.pendingOnRelay ?? testResult?.pendingCount}</span>
              )}
            {(state.relayTelegramEnabled ?? testResult?.telegramEnabled) ? (
              <span>Telegram: active</span>
            ) : null}
          </div>
        )}

        {notice && (
          <p className="remote-inbox__notice" data-testid="inbox-notice">
            {notice}
          </p>
        )}
        {(error || state?.lastError) && (
          <p className="connect-agent-dialog__error" data-testid="inbox-error">
            {error ?? state?.lastError}
          </p>
        )}
      </section>
    </div>
  );
}
