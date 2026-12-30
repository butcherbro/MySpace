import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ConnectAgentDialog } from "./ConnectAgentDialog";
import type { InboxState, WorkspaceGateway } from "../services/workspace-gateway";

function buildGateway() {
  let state: InboxState = {
    enabled: false,
    relayUrl: "",
    hasToken: false,
    targetBoardId: null,
    placement: "canvas",
    allowInsecureHttp: false,
    pulling: false,
    lastPullAt: null,
    lastPulledCount: 0,
    totalPulledCount: 0,
    pendingOnRelay: null,
    relayTelegramEnabled: null,
    relayUsedBytes: null,
    relayMaxBytes: null,
    lastError: null,
  };

  const getInboxState = vi.fn(async () => ({ ...state }));
  const saveInboxSettings = vi.fn(async (input) => {
    state = {
      ...state,
      enabled: input.enabled,
      relayUrl: input.relayUrl,
      hasToken:
        input.pullToken === undefined ? state.hasToken : Boolean(input.pullToken && input.pullToken.length > 0),
      targetBoardId: input.targetBoardId,
      placement: input.placement,
      allowInsecureHttp: input.allowInsecureHttp,
    };
    return { ...state };
  });
  const testInboxConnection = vi.fn(async () => ({
    ok: true,
    pendingCount: 2,
    usedBytes: 512 * 1024,
    maxBytes: 100 * 1024 * 1024,
    telegramEnabled: true,
  }));
  const pullInboxNow = vi.fn(async () => {
    state = {
      ...state,
      lastPullAt: Date.now(),
      lastPulledCount: 2,
      totalPulledCount: state.totalPulledCount + 2,
      pendingOnRelay: 0,
    };
    return {
      pulledCount: 2,
      pendingCount: 0,
      touchedBoards: ["board-inbox"],
      state: { ...state },
    };
  });

  const gateway = {
    getMcpConnectionInfo: vi.fn(async () => ({
      command: "/Applications/myspace.app/Contents/MacOS/myspace",
      args: ["--mcp"],
      platform: "macos" as const,
    })),
    listBoards: vi.fn(async () => [
      { id: "home", title: "Home", parentBoardId: null, colorToken: "ink", symbol: null, coverAsset: null, revision: 1 },
      { id: "b-res", title: "Research", parentBoardId: "home", colorToken: "sky", symbol: null, coverAsset: null, revision: 1 },
    ]),
    getInboxState,
    saveInboxSettings,
    testInboxConnection,
    pullInboxNow,
    onInboxState: vi.fn(async () => () => {}),
  } as unknown as WorkspaceGateway;

  return { gateway, saveInboxSettings, testInboxConnection, pullInboxNow };
}

describe("RemoteInboxPanel inside ConnectAgentDialog", () => {
  it("opens directly in Remote Inbox mode, tests connection, saves token to Keychain/DPAPI, and pulls", async () => {
    const { gateway, saveInboxSettings, testInboxConnection, pullInboxNow } = buildGateway();
    render(<ConnectAgentDialog gateway={gateway} initialMode="inbox" onClose={() => {}} />);

    await waitFor(() => expect(screen.getByTestId("remote-inbox-panel")).toBeInTheDocument());

    fireEvent.change(screen.getByTestId("inbox-relay-url"), {
      target: { value: "https://inbox.example.com" },
    });
    fireEvent.change(screen.getByTestId("inbox-pull-token"), {
      target: { value: "secret-pull-token-12345" },
    });
    fireEvent.change(screen.getByTestId("inbox-target-board"), {
      target: { value: "b-res" },
    });
    fireEvent.change(screen.getByTestId("inbox-placement"), {
      target: { value: "unsorted" },
    });
    fireEvent.click(screen.getByTestId("inbox-enabled-toggle"));

    fireEvent.click(screen.getByTestId("inbox-test-btn"));
    await waitFor(() => expect(testInboxConnection).toHaveBeenCalledTimes(1));
    expect(screen.getByTestId("inbox-notice")).toHaveTextContent("Connected — 2 queued");
    expect(screen.getByTestId("inbox-notice")).toHaveTextContent("Telegram bot active");

    fireEvent.click(screen.getByTestId("inbox-save-btn"));
    await waitFor(() => expect(saveInboxSettings).toHaveBeenCalledTimes(1));
    expect(saveInboxSettings).toHaveBeenCalledWith({
      enabled: true,
      relayUrl: "https://inbox.example.com",
      pullToken: "secret-pull-token-12345",
      targetBoardId: "b-res",
      placement: "unsorted",
      allowInsecureHttp: false,
    });
    expect(screen.getByTestId("inbox-token-saved")).toHaveTextContent("Saved in Keychain / DPAPI");

    fireEvent.click(screen.getByTestId("inbox-pull-now-btn"));
    await waitFor(() => expect(pullInboxNow).toHaveBeenCalledTimes(1));
    expect(screen.getByTestId("inbox-notice")).toHaveTextContent("Pulled 2 items into MySpace.");
  });

  it("reveals the explicit HTTP opt-in checkbox only for non-private http:// hosts", async () => {
    const { gateway } = buildGateway();
    render(<ConnectAgentDialog gateway={gateway} onClose={() => {}} />);

    fireEvent.click(screen.getByTestId("agents-mode-inbox"));
    await waitFor(() => expect(screen.getByTestId("remote-inbox-panel")).toBeInTheDocument());

    // Tailscale IP over http:// is allowed without warning checkbox:
    fireEvent.change(screen.getByTestId("inbox-relay-url"), {
      target: { value: "http://100.80.1.2:8787" },
    });
    expect(screen.queryByTestId("inbox-allow-http")).toBeNull();

    // Public domain over plain http:// shows the opt-in checkbox:
    fireEvent.change(screen.getByTestId("inbox-relay-url"), {
      target: { value: "http://vps.example.com:8787" },
    });
    expect(screen.getByTestId("inbox-allow-http")).toBeInTheDocument();
  });
});
