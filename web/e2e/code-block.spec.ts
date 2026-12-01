/** Code blocks: fence input without leftover backticks, Notion-style chrome, copy and captions (SPEC §4.4, §8.4). */
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { E2E_VAULT } from "./environment.js";
import { expect, signIn, test } from "./fixtures.js";

const EDITOR = ".editor-surface .tiptap";

test("code block hides ``` notation, highlights syntax, copies code, and persists captions to Markdown", async ({ page, context }, info) => {
  await signIn(page);
  if (info.project.name !== "webkit") {
    await context.grantPermissions(["clipboard-read", "clipboard-write"]).catch(() => undefined);
  }
  const path = `CodeBlock-${info.project.name}-${randomUUID()}.md`;
  const response = await page.request.post("/api/v1/vaults/personal/notes", {
    data: { path, content: "# Code demo\n\nStart here\n\nEnd line\n" },
  });
  expect(response.ok(), await response.text()).toBe(true);
  await page.goto(`/v/personal/${encodeURIComponent(path)}`);

  const editor = page.locator(EDITOR);
  await expect(editor).toContainText("Start here");
  await editor.getByText("Start here", { exact: true }).click();
  await page.keyboard.press("End");
  await page.keyboard.press("Enter");

  // Type ```javascript + Enter: fence notation must disappear cleanly into a styled code block.
  await page.keyboard.type("```javascript");
  await page.keyboard.press("Enter");
  await page.keyboard.type("aaa something");
  await page.keyboard.press("Enter");
  await page.keyboard.type("and something else");

  // Click outside the code block: no ``` notation remains anywhere in the block.
  await editor.getByText("End line", { exact: true }).click();

  const block = editor.locator(".mb-code-block").first();
  await expect(block).toBeVisible();
  await expect(block.locator("pre code")).toHaveText("aaa something\nand something else");
  await expect(block.locator("pre code")).not.toContainText("```");
  await expect(block.locator(".mb-code-lang")).toHaveValue("javascript");
  await expect(block.locator(".mb-tok-keyword")).toHaveText("else");

  // Copy button copies exact code content and gives visual confirmation.
  const copyButton = block.locator(".mb-code-copy");
  await copyButton.click();
  await expect(copyButton).toHaveAttribute("data-copied", "true");
  if (info.project.name !== "webkit") {
    const copied = await page.evaluate(() => navigator.clipboard.readText().catch(() => null));
    if (copied !== null) expect(copied).toBe("aaa something\nand something else");
  }

  // Wrap toggle toggles wrapping locally.
  const wrapButton = block.locator(".mb-code-wrap");
  await wrapButton.click();
  await expect(wrapButton).toHaveAttribute("aria-pressed", "true");
  await expect(block).toHaveClass(/mb-code-wrapped/);

  // Caption button adds a caption below the code block and persists plain Markdown.
  const captionButton = block.locator(".mb-code-caption-btn");
  await captionButton.click();
  const captionInput = block.locator(".mb-code-caption-input");
  await expect(captionInput).toBeVisible();
  await captionInput.fill("Explains what this JavaScript block does");
  await captionInput.press("Enter");

  await expect(block.locator(".mb-code-caption-text")).toHaveText("Explains what this JavaScript block does");

  const disk = () => readFileSync(join(E2E_VAULT, path), "utf8");
  await expect.poll(disk, { timeout: 15_000 }).toContain(
    '```javascript caption="Explains what this JavaScript block does"\naaa something\nand something else\n```',
  );

  // Language switch updates disk Markdown while keeping the caption intact.
  await block.locator(".mb-code-lang").selectOption("typescript");
  await expect.poll(disk, { timeout: 15_000 }).toContain(
    '```typescript caption="Explains what this JavaScript block does"\naaa something\nand something else\n```',
  );

  await page.screenshot({ path: info.outputPath("code-block.png") });

  // Reload confirms persistence and clean rendering after round-trip.
  await page.reload();
  const reloaded = editor.locator(".mb-code-block").first();
  await expect(reloaded.locator(".mb-code-lang")).toHaveValue("typescript");
  await expect(reloaded.locator("pre code")).toHaveText("aaa something\nand something else");
  await expect(reloaded.locator(".mb-code-caption-text")).toHaveText("Explains what this JavaScript block does");
});
