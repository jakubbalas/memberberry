// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { Editor } from "@tiptap/core";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { applyUpdate, Doc } from "yjs";

import { codeInfoCodec, load, schema, updateFromMarkdown } from "../notes.js";
import { createYjsBinding, PROSEMIRROR_ROOT } from "./collaboration.js";
import { CodeBlockView, languageLabel } from "./code-block-view.js";
import { standaloneHtml } from "./export.js";
import { mermaidViews } from "./mermaid-view.js";
import { createMemberberryExtensions } from "./schema.js";
import { editorMarkdown } from "./source.js";

const cleanups: (() => void)[] = [];

beforeAll(async () => {
  await load(readFileSync("src/wasm/mb_bg.wasm"));
});

afterEach(() => {
  for (const cleanup of cleanups.splice(0)) cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function open(markdown: string, editable = true) {
  const ydoc = new Doc();
  applyUpdate(ydoc, await updateFromMarkdown(markdown));
  const element = document.createElement("div");
  document.body.append(element);
  const editor = new Editor({
    element,
    editable,
    extensions: [
      ...createMemberberryExtensions(await schema()),
      mermaidViews(),
      createYjsBinding(ydoc.getXmlFragment(PROSEMIRROR_ROOT)),
    ],
  });
  cleanups.push(() => {
    editor.destroy();
    ydoc.destroy();
    element.remove();
  });
  return { editor, ydoc, element };
}

function stubClipboard(writeText: (text: string) => Promise<void>): void {
  const previous = Object.getOwnPropertyDescriptor(navigator, "clipboard");
  Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
  cleanups.push(() => {
    if (previous === undefined) Reflect.deleteProperty(navigator, "clipboard");
    else Object.defineProperty(navigator, "clipboard", previous);
  });
}

describe("code block view", () => {
  it("renders Notion-style chrome, syntax decorations, language picker, wrap toggle, copy and caption", async () => {
    const { editor, ydoc } = await open('# Code\n\n```javascript caption="Explains what it does"\naaa something\nand something else\n```\n');
    const block = editor.view.dom.querySelector<HTMLElement>(".mb-code-block");
    expect(block).not.toBeNull();
    expect(block?.querySelector<HTMLSelectElement>(".mb-code-lang")?.value).toBe("javascript");
    expect(block?.querySelector(".mb-tok-keyword")?.textContent).toBe("else");
    expect(block?.querySelector(".mb-code-caption-text")?.textContent).toBe("Explains what it does");
    expect(block?.querySelector<HTMLElement>(".mb-code-caption-wrap")?.hidden).toBe(false);

    // Wrap toggles local presentation without mutating the note Markdown.
    const before = await editorMarkdown(ydoc);
    const wrap = block?.querySelector<HTMLButtonElement>(".mb-code-wrap");
    wrap?.click();
    expect(block?.classList.contains("mb-code-wrapped")).toBe(true);
    expect(wrap?.getAttribute("aria-pressed")).toBe("true");
    expect(await editorMarkdown(ydoc)).toBe(before);
  });

  it("copies exact code text to clipboard and resets confirmation cleanly", async () => {
    vi.useFakeTimers();
    const writeText = vi.fn().mockResolvedValue(undefined);
    stubClipboard(writeText);

    const { editor } = await open('# Code\n\n```js caption="Not copied"\nconst a = 1;\n```\n');
    const copy = editor.view.dom.querySelector<HTMLButtonElement>(".mb-code-copy");
    expect(copy).not.toBeNull();
    copy?.click();
    await vi.waitFor(() => { expect(writeText).toHaveBeenCalledWith("const a = 1;"); });
    await vi.waitFor(() => { expect(copy?.dataset["copied"]).toBe("true"); });
    expect(editor.view.dom.querySelector(".mb-code-status")?.textContent).toBe("Code copied to clipboard");

    vi.advanceTimersByTime(2000);
    expect(copy?.dataset["copied"]).toBeUndefined();
    expect(copy?.getAttribute("aria-label")).toBe("Copy code");
  });

  it("reports clipboard failures cleanly without unhandled rejections", async () => {
    const writeText = vi.fn().mockRejectedValue(new Error("denied"));
    stubClipboard(writeText);

    const { editor } = await open("# Code\n\n```rust\nfn main() {}\n```\n");
    editor.view.dom.querySelector<HTMLButtonElement>(".mb-code-copy")?.click();
    await vi.waitFor(() => {
      expect(editor.view.dom.querySelector(".mb-code-status")?.textContent).toBe("Could not copy code");
    });
  });

  it("adds, edits, cancels and clears captions as plain Markdown (C2)", async () => {
    const { editor, ydoc } = await open("# Code\n\n```javascript\nconsole.log(1);\n```\n");
    const block = editor.view.dom.querySelector<HTMLElement>(".mb-code-block");
    const captionBtn = block?.querySelector<HTMLButtonElement>(".mb-code-caption-btn");
    const captionInput = block?.querySelector<HTMLInputElement>(".mb-code-caption-input");
    const captionText = block?.querySelector<HTMLElement>(".mb-code-caption-text");

    expect(block?.querySelector<HTMLElement>(".mb-code-caption-wrap")?.hidden).toBe(true);

    // Add a caption with quotes and emoji.
    captionBtn?.click();
    expect(captionInput?.hidden).toBe(false);
    if (captionInput !== null && captionInput !== undefined) {
      captionInput.value = 'Logs "1" 🫐';
      captionInput.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    }
    expect(captionText?.textContent).toBe('Logs "1" 🫐');
    // CommonMark resolves backslash escapes in fence info strings, so `\"` is written as `\\"`.
    expect(await editorMarkdown(ydoc)).toContain('```javascript caption="Logs \\\\"1\\\\" 🫐"\nconsole.log(1);\n```');

    // Escape cancels an uncommitted edit.
    captionText?.click();
    if (captionInput !== null && captionInput !== undefined) {
      captionInput.value = "Discarded";
      captionInput.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    }
    expect(captionText?.textContent).toBe('Logs "1" 🫐');

    // Clearing removes the caption attribute from Markdown.
    captionText?.click();
    if (captionInput !== null && captionInput !== undefined) {
      captionInput.value = "   ";
      captionInput.dispatchEvent(new FocusEvent("blur"));
    }
    expect(block?.querySelector<HTMLElement>(".mb-code-caption-wrap")?.hidden).toBe(true);
    expect(await editorMarkdown(ydoc)).toBe("# Code\n\n```javascript\nconsole.log(1);\n```\n");
  });

  it("updates language while preserving caption and unknown languages", async () => {
    const { editor, ydoc } = await open('# Code\n\n```elixir caption="Pipeline"\n1 |> IO.inspect()\n```\n');
    const select = editor.view.dom.querySelector<HTMLSelectElement>(".mb-code-lang");
    expect(select?.value).toBe("elixir");

    if (select !== null) {
      select.value = "python";
      select.dispatchEvent(new Event("change", { bubbles: true }));
    }
    expect(await editorMarkdown(ydoc)).toContain('```python caption="Pipeline"\n1 |> IO.inspect()\n```');
  });

  it("keeps copy working in read-only mode while hiding caption editing", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    stubClipboard(writeText);

    const { editor } = await open('# Read only\n\n```py caption="Static note"\nprint(1)\n```\n', false);
    const block = editor.view.dom.querySelector<HTMLElement>(".mb-code-block");
    expect(block?.querySelector<HTMLSelectElement>(".mb-code-lang")?.disabled).toBe(true);
    expect(block?.querySelector<HTMLButtonElement>(".mb-code-caption-btn")?.hidden).toBe(true);
    expect(block?.querySelector<HTMLElement>(".mb-code-caption-text")?.textContent).toBe("Static note");
    expect(block?.querySelector<HTMLElement>(".mb-code-caption-text")?.getAttribute("role")).toBeNull();

    block?.querySelector<HTMLButtonElement>(".mb-code-copy")?.click();
    await vi.waitFor(() => { expect(writeText).toHaveBeenCalledWith("print(1)"); });
  });

  it("strips code block editing chrome from standalone HTML export while keeping the caption", async () => {
    const { editor } = await open('# Export\n\n```ts caption="Exported caption"\nconst x = 1;\n```\n');
    const html = await standaloneHtml({ root: editor.view.dom, title: "Export" });
    expect(html).not.toContain("mb-code-toolbar");
    expect(html).not.toContain("mb-code-caption-input");
    expect(html).toContain("Exported caption");
    expect(html).toContain("const");
  });

  it("maps aliases and unknown language labels cleanly and round-trips through WASM codec", async () => {
    expect(languageLabel("")).toBe("Plain text");
    expect(languageLabel("js")).toBe("JavaScript");
    expect(languageLabel("rs")).toBe("Rust");
    expect(languageLabel("zig")).toBe("zig");

    const codec = await codeInfoCodec();
    const formatted = codec.format({ language: "ts", caption: "Typed", extra: "linenos" });
    expect(formatted).toBe('ts linenos caption="Typed"');
    expect(codec.parse(formatted)).toEqual({ language: "ts", caption: "Typed", extra: "linenos" });
    expect(CodeBlockView).toBeTypeOf("function");
  });
});
