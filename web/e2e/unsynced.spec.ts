/**
 * Notes out of sync in the desktop app's tree (`SPEC.md` §7.6.10), in a real browser.
 *
 * The tree, the menu and the workspace run for real against the E2E server; only the two
 * routes that exist solely in the desktop app's embedded server — the vault's offline state
 * and its retry — are answered here, and the page is marked as the app's, as that server
 * marks it. What this proves is what jsdom cannot: that the mark draws in the row beside the
 * note's other affordances, that a collapsed folder shows it, and that the retry is reachable
 * from the row's menu on every project, mobile included. The embedded server's half is in
 * `crates/mb-server/tests/desktop_connect.rs`.
 */

import type { Page } from "@playwright/test";

import { emptyVaultSlug } from "./environment.js";
import { expect, signIn, test } from "./fixtures.js";

const REASON = "the server would not accept it";

async function asDesktopApp(page: Page, vault: string, retried: string[]): Promise<void> {
  const page_ = new RegExp(`/v/${vault}(/|$|\\?)`);
  await page.route(page_, async (route) => {
    if (route.request().resourceType() !== "document") return route.continue();
    const response = await route.fetch();
    const body = (await response.text()).replace('<div id="app" ', '<div id="app" data-desktop="true" ');
    return route.fulfill({ response, body });
  });
  let held = [{ path: "Projects/Work.md", reason: REASON }];
  const state = (): string =>
    JSON.stringify({ server: true, online: true, pins: { vault: false, folders: [], notes: [] }, downloaded: ["Projects/Work.md"], held, recovered: [] });
  await page.route(`**/api/v1/vaults/${vault}/offline`, (route) => route.fulfill({ status: 200, contentType: "application/json", body: state() }));
  await page.route(`**/api/v1/vaults/${vault}/offline/retry`, (route) => {
    const asked = route.request().postDataJSON() as { path?: unknown };
    retried.push(String(asked.path));
    held = [];
    return route.fulfill({ status: 200, contentType: "application/json", body: state() });
  });
}

test("a held note is marked in the tree and can be retried from its menu", async ({ page }, info) => {
  await signIn(page);
  const vault = emptyVaultSlug(info.project.name, "unsynced");
  for (const [path, title] of [["Plan.md", "Plan"], ["Projects/Work.md", "Work"]] as const) {
    const created = await page.request.post(`/api/v1/vaults/${vault}/notes`, { data: { path, content: `# ${title}\n` } });
    expect(created.ok()).toBe(true);
  }
  const retried: string[] = [];
  await asDesktopApp(page, vault, retried);
  await page.goto(`/v/${vault}`);
  if (info.project.name === "mobile") await page.getByRole("button", { name: "Show Navigation", exact: true }).click();

  await expect(page.locator(".held-notice")).toHaveText(/^1 note isn't synced/);
  const tree = page.getByRole("tree", { name: "Notes", exact: true });
  const folder = tree.getByRole("treeitem", { name: "Projects", exact: true });
  await expect(folder.locator(".tree-unsynced")).toBeVisible();
  await folder.click();
  const work = tree.getByRole("treeitem", { name: "Work", exact: true });
  const mark = work.locator(".tree-unsynced");
  await expect(mark).toBeVisible();
  await expect(mark).toHaveAttribute("title", `Not synced: ${REASON}`);
  // The mark sits inside the row, after the label, and does not push the actions out of it.
  const [row, label, marked] = await Promise.all([work.boundingBox(), work.locator(".tree-label").boundingBox(), mark.boundingBox()]);
  expect(marked?.x ?? 0).toBeGreaterThanOrEqual((label?.x ?? 0) + (label?.width ?? 0) - 1);
  expect((marked?.x ?? 0) + (marked?.width ?? 0)).toBeLessThanOrEqual((row?.x ?? 0) + (row?.width ?? 0));
  await expect(tree.getByRole("treeitem", { name: "Plan", exact: true }).locator(".tree-unsynced")).toHaveCount(0);
  await page.screenshot({ path: info.outputPath("unsynced-tree.png") });

  if (info.project.name === "mobile") await work.getByRole("button", { name: "Note actions for Work", exact: true }).click();
  else await work.click({ button: "right" });
  const retry = page.getByRole("menuitem", { name: "Retry sync", exact: true });
  await expect(retry).toBeVisible();
  await page.screenshot({ path: info.outputPath("unsynced-menu.png") });
  await retry.click();

  await expect(page.getByRole("status").filter({ hasText: "Synced." })).toBeVisible();
  expect(retried).toEqual(["Projects/Work.md"]);
  await expect(mark).toHaveCount(0);
  await expect(page.locator(".held-notice")).toHaveCount(0);
});
