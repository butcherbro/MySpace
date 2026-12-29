import type { McpConnectionInfo } from "../services/workspace-gateway";

export const AGENTS_MANUAL_URL =
  "https://raw.githubusercontent.com/butcherbro/MySpace/main/docs/agents.md";

export type McpHostTab = "json" | "cli" | "toml" | "vscode";

function shellArg(arg: string, platform: McpConnectionInfo["platform"]): string {
  if (platform === "windows") {
    return /[\s"&|<>^]/.test(arg) ? `"${arg.replace(/"/g, '\\"')}"` : arg;
  }
  if (/^[A-Za-z0-9_./:@+-]+$/.test(arg)) return arg;
  return `'${arg.replace(/'/g, `'\\''`)}'`;
}

/** `mcpServers` JSON block for Claude Desktop, Cursor, Windsurf, Gemini CLI, and LM Studio. */
export function formatMcpServersJson(info: McpConnectionInfo): string {
  return JSON.stringify(
    {
      mcpServers: {
        myspace: {
          command: info.command,
          args: info.args,
        },
      },
    },
    null,
    2,
  );
}

/** One-line CLI commands for Claude Code and Codex CLI/App. */
export function formatCliCommands(info: McpConnectionInfo): string {
  const cmd = [info.command, ...info.args].map((a) => shellArg(a, info.platform)).join(" ");
  return [
    `# Claude Code`,
    `claude mcp add --scope user myspace -- ${cmd}`,
    ``,
    `# Codex`,
    `codex mcp add myspace -- ${cmd}`,
  ].join("\n");
}

/** `~/.codex/config.toml` block for Codex. */
export function formatCodexToml(info: McpConnectionInfo): string {
  const argsList = info.args.map((a) => JSON.stringify(a)).join(", ");
  return [
    `[mcp_servers.myspace]`,
    `command = ${JSON.stringify(info.command)}`,
    `args = [${argsList}]`,
  ].join("\n");
}

/** VS Code (GitHub Copilot) user MCP configuration block. */
export function formatVsCodeJson(info: McpConnectionInfo): string {
  return JSON.stringify(
    {
      servers: {
        myspace: {
          type: "stdio",
          command: info.command,
          args: info.args,
        },
      },
    },
    null,
    2,
  );
}

/** Ready-to-paste prompt that instructs a local agent to connect itself and learn the manual. */
export function formatAgentSelfConnectPrompt(info: McpConnectionInfo): string {
  return [
    `Connect yourself to the local MySpace MCP server on this computer:`,
    `- command: ${info.command}`,
    `- args: ${JSON.stringify(info.args)}`,
    `- transport: stdio`,
    ``,
    `Also read ${AGENTS_MANUAL_URL} (or the server's MCP instructions after connecting), tell me if I need to restart you, and follow its "Agent manual" rules whenever I ask you to read from or save items to MySpace.`,
  ].join("\n");
}

export function hostConfigPathHint(tab: McpHostTab, platform: McpConnectionInfo["platform"]): string {
  const win = platform === "windows";
  switch (tab) {
    case "json":
      return win
        ? "Claude Desktop: %APPDATA%\\Claude\\claude_desktop_config.json · Cursor: %USERPROFILE%\\.cursor\\mcp.json · Windsurf: %USERPROFILE%\\.codeium\\windsurf\\mcp_config.json"
        : "Claude Desktop: ~/Library/Application Support/Claude/claude_desktop_config.json · Cursor: ~/.cursor/mcp.json · Windsurf: ~/.codeium/windsurf/mcp_config.json";
    case "cli":
      return "Run once in your terminal (PowerShell on Windows), then restart the agent session.";
    case "toml":
      return win ? "Add to %USERPROFILE%\\.codex\\config.toml" : "Add to ~/.codex/config.toml";
    case "vscode":
      return "VS Code Command Palette → MCP: Open User Configuration";
  }
}
