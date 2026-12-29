import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { WorkspaceGateway } from "../services/workspace-gateway";
import { ConnectAgentDialog } from "./ConnectAgentDialog";

const clipboardMocks = vi.hoisted(() => ({
  copyText: vi.fn(async () => undefined),
}));

vi.mock("../services/clipboard", () => ({
  copyText: clipboardMocks.copyText,
}));

function mockGateway(): WorkspaceGateway {
  return {
    getMcpConnectionInfo: vi.fn(async () => ({
      command: "/Applications/myspace.app/Contents/MacOS/myspace",
      args: ["--mcp"],
      platform: "macos" as const,
    })),
  } as unknown as WorkspaceGateway;
}

describe("ConnectAgentDialog", () => {
  beforeEach(() => {
    clipboardMocks.copyText.mockClear();
  });

  it("loads the binary path, switches host formats, and copies snippets & prompt", async () => {
    const onClose = vi.fn();
    render(<ConnectAgentDialog gateway={mockGateway()} onClose={onClose} />);

    await waitFor(() =>
      expect(screen.getByTestId("mcp-binary-path")).toHaveTextContent(
        "/Applications/myspace.app/Contents/MacOS/myspace",
      ),
    );

    expect(screen.getByTestId("mcp-config-snippet").textContent).toContain('"mcpServers"');

    fireEvent.click(screen.getByTestId("copy-mcp-snippet"));
    await waitFor(() =>
      expect(clipboardMocks.copyText).toHaveBeenCalledWith(
        expect.stringContaining('"command": "/Applications/myspace.app/Contents/MacOS/myspace"'),
      ),
    );

    fireEvent.click(screen.getByTestId("mcp-tab-cli"));
    expect(screen.getByTestId("mcp-config-snippet").textContent).toContain("claude mcp add");

    fireEvent.click(screen.getByTestId("copy-agent-prompt"));
    await waitFor(() =>
      expect(clipboardMocks.copyText).toHaveBeenCalledWith(
        expect.stringContaining("Connect yourself to the local MySpace MCP server"),
      ),
    );

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
