import { waitForCanvasReady } from "./gestures";
import { expect, test } from "./fixtures";

test("Connect Agent dialog opens from top bar and Trash drawer with ready-to-copy MCP configs", async ({
  page,
}) => {
  await page.goto("/");
  await waitForCanvasReady(page);

  await page.getByTestId("connect-agent-pill").click();
  const dialog = page.getByTestId("connect-agent-dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog.getByTestId("mcp-binary-path")).toHaveText(
    "/Applications/myspace.app/Contents/MacOS/myspace",
  );
  await expect(dialog.getByTestId("mcp-config-snippet")).toContainText('"mcpServers"');

  await dialog.getByTestId("mcp-tab-cli").click();
  await expect(dialog.getByTestId("mcp-config-snippet")).toContainText("claude mcp add");
  await expect(dialog.getByTestId("mcp-config-snippet")).toContainText("codex mcp add");

  await dialog.getByTestId("mcp-tab-toml").click();
  await expect(dialog.getByTestId("mcp-config-snippet")).toContainText("[mcp_servers.myspace]");

  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);

  // Also reachable from the Trash drawer utility footer alongside Devices & Backups.
  await page.getByRole("button", { name: "Open Trash" }).click();
  await page.getByTestId("trash-drawer-agents").click();
  await expect(page.getByTestId("connect-agent-dialog")).toBeVisible();
  await page.keyboard.press("Escape");

  // Remote Inbox (ADR-0014) opens directly in inbox mode from TrashDrawer and saves settings.
  await page.getByRole("button", { name: "Open Trash" }).click();
  await page.getByTestId("trash-drawer-inbox").click();
  const inboxPanel = page.getByTestId("remote-inbox-panel");
  await expect(inboxPanel).toBeVisible();

  await inboxPanel.getByTestId("inbox-relay-url").fill("https://inbox.example.com");
  await inboxPanel.getByTestId("inbox-pull-token").fill("pull-token-0123456789abcdef");
  await inboxPanel.getByTestId("inbox-enabled-toggle").check();
  await inboxPanel.getByTestId("inbox-test-btn").click();
  await expect(inboxPanel.getByTestId("inbox-notice")).toContainText("Connected");

  await inboxPanel.getByTestId("inbox-save-btn").click();
  await expect(inboxPanel.getByTestId("inbox-token-saved")).toBeVisible();
});
