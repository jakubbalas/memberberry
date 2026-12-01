/** Typing must not flicker the note's furniture (SPEC §7.4, §8.4). */
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { E2E_VAULT } from "./environment.js";
import { expect, lineKey, signIn, test } from "./fixtures.js";

const EDITOR = ".editor-surface .tiptap";

test("typing online changes neither the connection dot nor the block handles", async ({ page }, info) => {
  // Each keystroke is briefly one unsent change until the server acknowledges it. That round
  // trip once flashed "Reconnected — sending 1 unsent change" and hid the ⋯ handle on every key.
  await signIn(page);
  const path = `Typing steady ${info.project.name} ${randomUUID()}.md`;
  expect((await page.request.post("/api/v1/vaults/personal/notes", { data: { path, content: "# Title\n\nA steady line\n" } })).ok()).toBe(true);
  await page.goto(`/v/personal/${encodeURIComponent(path)}`);
  const status = page.locator(".connection-status");
  await expect(status).toHaveAttribute("data-state", "online", { timeout: 15_000 });
  await expect(status).toHaveAttribute("data-pending", "0", { timeout: 15_000 });
  await expect(status).toBeVisible();
  await expect(status).toHaveText("");

  await page.locator(EDITOR).getByText("A steady line").click();
  await lineKey(page, "End");
  await page.evaluate(() => {
    const changes: string[] = [];
    (window as unknown as { __steady: string[] }).__steady = changes;
    const watch = (selector: string, attributes: string[], text: boolean): void => {
      const element = document.querySelector(selector);
      if (element === null) { changes.push(`${selector} missing`); return; }
      new MutationObserver((records) => {
        for (const record of records) changes.push(`${selector} ${record.type} ${record.attributeName ?? ""}`);
      }).observe(element, { attributes: true, attributeFilter: attributes, childList: text, characterData: text, subtree: text });
    };
    watch(".connection-status", ["hidden", "title", "data-state", "aria-label"], true);
    watch(".block-handles", ["hidden"], false);
  });

  const typed = " typed without flicker";
  await page.keyboard.type(typed, { delay: 40 });
  await expect.poll(() => readFileSync(join(E2E_VAULT, path), "utf8"), { timeout: 15_000 }).toContain(`A steady line${typed}`);
  await expect(status).toHaveAttribute("data-pending", "0");

  const changes = await page.evaluate(() => (window as unknown as { __steady: string[] }).__steady);
  expect(changes).toEqual([]);
});
