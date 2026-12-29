import { describe, expect, it } from "vitest";
import {
  AGENTS_MANUAL_URL,
  formatAgentSelfConnectPrompt,
  formatCliCommands,
  formatCodexToml,
  formatMcpServersJson,
  formatVsCodeJson,
} from "./mcp-config";
import type { McpConnectionInfo } from "../services/workspace-gateway";

const macInfo: McpConnectionInfo = {
  command: "/Applications/myspace.app/Contents/MacOS/myspace",
  args: ["--mcp"],
  platform: "macos",
};

const winInfoWithSpaces: McpConnectionInfo = {
  command: "C:\\Users\\Alex Smith\\AppData\\Local\\myspace\\myspace.exe",
  args: ["--mcp"],
  platform: "windows",
};

describe("mcp-config formatters", () => {
  it("formats mcpServers JSON with proper backslash escaping on Windows", () => {
    const parsed = JSON.parse(formatMcpServersJson(winInfoWithSpaces));
    expect(parsed).toEqual({
      mcpServers: {
        myspace: {
          command: "C:\\Users\\Alex Smith\\AppData\\Local\\myspace\\myspace.exe",
          args: ["--mcp"],
        },
      },
    });
  });

  it("formats CLI commands cleanly on macOS and quotes paths with spaces on Windows", () => {
    const macCli = formatCliCommands(macInfo);
    expect(macCli).toContain(
      "claude mcp add --scope user myspace -- /Applications/myspace.app/Contents/MacOS/myspace --mcp",
    );
    expect(macCli).toContain(
      "codex mcp add myspace -- /Applications/myspace.app/Contents/MacOS/myspace --mcp",
    );

    const winCli = formatCliCommands(winInfoWithSpaces);
    expect(winCli).toContain(
      'claude mcp add --scope user myspace -- "C:\\Users\\Alex Smith\\AppData\\Local\\myspace\\myspace.exe" --mcp',
    );
  });

  it("formats valid Codex TOML and VS Code JSON", () => {
    const toml = formatCodexToml(winInfoWithSpaces);
    expect(toml).toContain("[mcp_servers.myspace]");
    expect(toml).toContain(
      'command = "C:\\\\Users\\\\Alex Smith\\\\AppData\\\\Local\\\\myspace\\\\myspace.exe"',
    );
    expect(toml).toContain('args = ["--mcp"]');

    const vscode = JSON.parse(formatVsCodeJson(macInfo));
    expect(vscode.servers.myspace).toEqual({
      type: "stdio",
      command: macInfo.command,
      args: ["--mcp"],
    });
  });

  it("includes the exact executable path and canonical manual URL in the agent prompt", () => {
    const prompt = formatAgentSelfConnectPrompt(macInfo);
    expect(prompt).toContain(macInfo.command);
    expect(prompt).toContain(AGENTS_MANUAL_URL);
  });
});
