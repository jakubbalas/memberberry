// @vitest-environment jsdom
import { existsSync, readFileSync } from "node:fs";
import { Editor, type Extensions } from "@tiptap/core";
import { NodeSelection } from "@tiptap/pm/state";
import { afterEach, beforeAll, expect, it, vi } from "vitest";
import { applyUpdate, Doc, encodeStateAsUpdate, XmlElement, XmlText } from "yjs";
import { load, schema, updateFromMarkdown, markdownFromUpdate } from "../notes.js";
import { createYjsBinding, PROSEMIRROR_ROOT } from "./collaboration.js";
import { createMemberberryExtensions } from "./schema.js";
import { mountBlockHandles, type BlockHandlesOptions } from "./block-handles.js";
import { Awareness } from "y-protocols/awareness";
import { createConnectionStatus } from "./collaboration.js";
import { SCHEMA_VERSION } from "./schema-revision.js";
import { emojiAutocomplete } from "./emoji-autocomplete.js";

const cleanups: (() => void)[] = [];
beforeAll(async () => { await load(readFileSync("src/wasm/mb_bg.wasm")); });
afterEach(() => { for (const close of cleanups.splice(0)) close(); vi.restoreAllMocks(); });
async function open(markdown = "# Title\n\nAlpha\n\nBeta\n\nGamma\n", extra: Partial<Omit<BlockHandlesOptions, "editor" | "document" | "panel">> = {}, extensions: Extensions = []) {
  const panel = document.createElement("section"); panel.className = "note-pane";
  const surface = document.createElement("div"); panel.append(surface); document.body.append(panel);
  const ydoc = new Doc(); applyUpdate(ydoc, await updateFromMarkdown(markdown));
  const editor = new Editor({ element: surface, editorProps: { handleScrollToSelection: () => true }, extensions: [...createMemberberryExtensions(await schema()), ...extensions, createYjsBinding(ydoc.getXmlFragment(PROSEMIRROR_ROOT))] });
  const handles = mountBlockHandles({ editor, document: ydoc, panel, noteKey: `fixture-${ydoc.clientID}`, ...extra });
  cleanups.push(() => { handles.destroy(); editor.destroy(); ydoc.destroy(); panel.remove(); });
  const start = (index: number) => { let pos = 0; for (let i = 0; i < index; i++) pos += editor.state.doc.child(i).nodeSize; return pos; };
  const group = Array.from(document.querySelectorAll<HTMLElement>(".block-handles")).at(-1);
  const menu = Array.from(document.querySelectorAll<HTMLElement>(".block-move-menu")).at(-1);
  if (!group || !menu) throw new Error("missing own controller portals");
  const control = (label: string) => {
    const found = group.querySelector<HTMLButtonElement>(`[aria-label="${label}"]`) ?? menu.querySelector<HTMLButtonElement>(`[aria-label="${label}"]`);
    if (!found) throw new Error(`missing ${label}`); return found;
  };
  const saved = () => markdownFromUpdate(encodeStateAsUpdate(ydoc));
  return { editor, ydoc, panel, handles, start, control, saved, group, menu };
}
it("lets Escape dismiss emoji suggestions without selecting the block", async () => {
  const f = await open("# Title\n\nBody\n", {}, [emojiAutocomplete([
    { shortcode: "tada", glyph: "🎉", category: "activities", aliases: [], supportsSkinTone: false },
  ])]);
  f.editor.commands.setTextSelection(f.start(1) + 1);
  f.editor.view.focus();
  f.editor.commands.insertContent(":t");
  expect(document.querySelector(".emoji-autocomplete")).not.toBeNull();
  const before = f.editor.state.selection;
  f.editor.view.dom.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  expect(f.control("Clear block selection").hidden).toBe(true);
  expect(f.editor.state.selection.eq(before)).toBe(true);
  expect(document.querySelector(".emoji-autocomplete")).toBeNull();
  f.editor.view.dom.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  expect(f.control("Clear block selection").hidden).toBe(false);
});

it("offers a collapsed-caret keyboard/touch menu outside content, moves real Yjs text and returns editing focus", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(2) + 3);
  const key = new KeyboardEvent("keydown", { key: "F10", altKey: true, shiftKey: true, bubbles: true, cancelable: true });
  f.editor.view.dom.dispatchEvent(key);
  expect(key.defaultPrevented).toBe(true);
  const menu = document.querySelector<HTMLElement>(".block-move-menu");
  expect(menu?.hidden).toBe(false);
  expect(menu?.textContent).not.toContain("Single-editor rearrangement only");
  expect(document.activeElement).toBe(f.control("Move up"));
  expect(f.editor.view.dom.querySelector("button")).toBeNull();
  // jsdom does not perform keyboard/touch default activation; real browser proof belongs to integration.
  f.control("Move up").click();
  expect(await f.saved()).toBe("# Title\n\nBeta\n\nAlpha\n\nGamma\n");
  expect(f.editor.state.doc.resolve(f.editor.state.selection.head).parent.textContent).toBe("Beta");
  expect(f.editor.view.hasFocus()).toBe(true);
  f.control("Block actions").click();
  expect(menu?.hidden).toBe(false);
});
it("keeps disabled boundaries honest, supports menu arrows/Escape and leaves plain Alt-F10 alone", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 1);
  expect(f.handles.focus()).toBe(true);
  expect(f.control("Move up").disabled).toBe(true);
  expect(document.activeElement).toBe(f.control("Move down"));
  const escape = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
  f.control("Move down").dispatchEvent(escape);
  expect(escape.defaultPrevented).toBe(true); expect(f.editor.view.hasFocus()).toBe(true);
  expect(document.querySelector<HTMLElement>(".block-move-menu")?.hidden).toBe(true);
  const plain = new KeyboardEvent("keydown", { key: "F10", altKey: true, bubbles: true, cancelable: true }); f.editor.view.dom.dispatchEvent(plain);
  expect(plain.defaultPrevented).toBe(false);
  f.editor.commands.setTextSelection(f.start(2) + 1); f.handles.focus();
  f.control("Move up").dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  expect(document.activeElement).toBe(f.control("Move down"));
});
it("rejects retained menu actions after waiting/source/read-only/composition/doc changes and teardown", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(2) + 1); f.handles.focus();
  const retained = f.control("Move up"); const before = await f.saved();
  f.panel.dataset["body"] = "waiting"; retained.click(); expect(await f.saved()).toBe(before);
  delete f.panel.dataset["body"]; f.handles.focus();
  f.editor.setEditable(false); retained.click(); expect(await f.saved()).toBe(before);
  f.editor.setEditable(true); f.handles.focus();
  f.editor.view.dom.dispatchEvent(new Event("compositionstart", { bubbles: true })); retained.click(); expect(await f.saved()).toBe(before);
  f.editor.view.dom.dispatchEvent(new Event("compositionend", { bubbles: true })); f.handles.focus();
  f.editor.view.dispatch(f.editor.state.tr.insertText("!"));
  const changed = await f.saved(); retained.click(); expect(await f.saved()).toBe(changed);
  expect(document.querySelector<HTMLElement>(".block-move-menu")?.hidden).toBe(true);
  f.handles.destroy(); f.handles.destroy(); retained.click(); expect(await f.saved()).toBe(changed);
  expect(document.querySelector(".block-handles")).toBeNull();
});
it("captures the actual native caret before keyboard focus handoff instead of a stale model selection", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 1);
  const text = f.editor.view.dom.querySelectorAll("p")[1]?.firstChild; if (!text) throw new Error("missing beta text");
  document.getSelection()?.setBaseAndExtent(text, 2, text, 2);
  f.editor.view.dom.dispatchEvent(new KeyboardEvent("keydown", { key: "F10", altKey: true, shiftKey: true, bubbles: true, cancelable: true }));
  f.control("Move up").click(); expect(await f.saved()).toBe("# Title\n\nBeta\n\nAlpha\n\nGamma\n");
});
it("uses only one hovered root group, cancels native node dragging, coalesces geometry and clears every portal/frame", async () => {
  const f = await open("# Title\n\n| H |\n| --- |\n| A |\n\nAfter\n");
  const cell = f.editor.view.dom.querySelector("td"); if (!cell) throw new Error("missing cell");
  cell.dispatchEvent(new MouseEvent("pointermove", { bubbles: true, clientX: 120, clientY: 140 }));
  expect(f.control("Move table").draggable).toBe(false);
  expect(document.querySelectorAll(".block-handles")).toHaveLength(1);
  const native = new Event("dragstart", { bubbles: true, cancelable: true }); f.control("Move table").dispatchEvent(native); expect(native.defaultPrevented).toBe(true);
  const frame = vi.spyOn(window, "requestAnimationFrame");
  for (let i = 0; i < 20; i++) window.dispatchEvent(new Event("resize"));
  expect(frame.mock.calls.length).toBeLessThanOrEqual(1);
  f.editor.destroy(); expect(document.querySelector(".block-handles")).toBeNull(); expect(document.querySelector(".block-move-menu")).toBeNull();
});
function pointer(type: string, x: number, y: number): MouseEvent {
  const event = new MouseEvent(type, { bubbles: true, cancelable: true, clientX: x, clientY: y, button: 0 });
  Object.defineProperties(event, { pointerId: { value: 7 }, pointerType: { value: "mouse" }, isPrimary: { value: true } }); return event;
}
it("pointer-drags a complete block to a nonadjacent boundary without a PM/native drag transaction", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 2);
  vi.spyOn(f.panel, "getBoundingClientRect").mockReturnValue({ left: 0, right: 700, top: 0, bottom: 600, width: 700, height: 600, x: 0, y: 0, toJSON: () => ({}) });
  for (let i = 0; i < 4; i++) {
    const el = f.editor.view.nodeDOM(f.start(i)); if (!(el instanceof HTMLElement)) throw new Error("missing root DOM");
    vi.spyOn(el, "getBoundingClientRect").mockReturnValue({ left: 100, right: 600, top: 50 + i * 100, bottom: 90 + i * 100, width: 500, height: 40, x: 100, y: 50 + i * 100, toJSON: () => ({}) });
  }
  f.handles.refresh(); const grip = f.control("Move paragraph");
  const down = pointer("pointerdown", 90, 160); grip.dispatchEvent(down); expect(down.defaultPrevented).toBe(true);
  document.dispatchEvent(pointer("pointermove", 130, 410));
  await new Promise<void>(resolve => window.requestAnimationFrame(() => resolve()));
  expect(document.querySelector<HTMLElement>(".block-drop-indicator")?.hidden).toBe(false);
  document.dispatchEvent(pointer("pointerup", 130, 410));
  expect(await f.saved()).toBe("# Title\n\nBeta\n\nGamma\n\nAlpha\n");
  expect(f.editor.state.doc.resolve(f.editor.state.selection.head).parent.textContent).toBe("Alpha");
});
it("cancels a pointer drag on editor-local Escape and ignores foreign/native transferred drop data", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 1); f.handles.refresh();
  const before = await f.saved();
  f.control("Move paragraph").dispatchEvent(pointer("pointerdown", 20, 20));
  const key = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }); f.editor.view.dom.dispatchEvent(key);
  expect(key.defaultPrevented).toBe(true);
  const foreign = new Event("drop", { bubbles: true, cancelable: true });
  Object.defineProperty(foreign, "dataTransfer", { value: { getData: () => "foreign-note-node", types: ["text/html"] } });
  f.control("Move paragraph").dispatchEvent(foreign); expect(foreign.defaultPrevented).toBe(true);
  document.dispatchEvent(pointer("pointerup", 200, 400)); expect(await f.saved()).toBe(before);
});
it("renders token-based targets, print hiding and gutter styles only outside authored content", () => {
  expect(existsSync("src/editor/block-handles.css"), "movement stylesheet exists").toBe(true);
  if (!existsSync("src/editor/block-handles.css")) return;
  const css = readFileSync("src/editor/block-handles.css", "utf8");
  expect(css).toContain("var(--touch-target-min)"); expect(css).toContain("@media print");
  expect(css).toContain(".block-handles-host .ProseMirror"); expect(css).not.toMatch(/#[0-9a-f]{3,8}\b|rgba?\(/i);
});
it("closes on known peers, offline transport and duplicate mounted keys without claiming absence is a lock", async () => {
  const connection = createConnectionStatus(); connection.set({ connected: true, synced: true, pending: 0 });
  const f = await open(undefined, { connection, noteKey: "same-key" });
  f.editor.commands.setTextSelection(f.start(2) + 1); f.handles.focus(); const retained = f.control("Move up"); const before = await f.saved();
  connection.set({ connected: false, synced: false, pending: 0 }); expect(document.querySelector<HTMLElement>(".block-move-menu")?.hidden).toBe(true);
  retained.click(); expect(await f.saved()).toBe(before);
  connection.set({ connected: true, synced: true, pending: 0 }); f.handles.focus();
  const g = await open(undefined, { noteKey: "same-key" }); retained.click(); expect(await f.saved()).toBe(before);
  g.handles.destroy(); f.handles.focus(); retained.click(); expect(await f.saved()).not.toBe(before);
  const remoteDoc = new Doc(); const awareness = new Awareness(remoteDoc); cleanups.push(() => { awareness.destroy(); remoteDoc.destroy(); });
  const h = await open(undefined, { awareness }); h.editor.commands.setTextSelection(h.start(2) + 1); h.handles.focus(); const peerBefore = await h.saved();
  awareness.states.set(12345, { user: { name: "known" } }); awareness.emit("change", [{ added: [12345], updated: [], removed: [] }, "probe"]);
  expect(h.menu.hidden).toBe(true);
  h.control("Move up").click();
  expect(await h.saved()).toBe(peerBefore);
});
it("pairs controller-global listeners and cancels its pending frame exactly once on teardown", async () => {
  const f = await open(); f.handles.destroy();
  const add = vi.spyOn(document, "addEventListener"); const remove = vi.spyOn(document, "removeEventListener");
  const request = vi.spyOn(window, "requestAnimationFrame").mockReturnValue(991); const cancel = vi.spyOn(window, "cancelAnimationFrame");
  const handles = mountBlockHandles({ editor: f.editor, document: f.ydoc, panel: f.panel, noteKey: "cleanup" });
  f.editor.commands.setTextSelection(f.start(1) + 1); handles.refresh(); expect(request).toHaveBeenCalledTimes(1);
  handles.destroy(); handles.destroy(); expect(cancel).toHaveBeenCalledWith(991);
  const eventTypes = new Set(["pointerdown", "pointermove", "pointerup", "pointercancel", "focusin", "scroll"]);
  const additions = add.mock.calls.filter(call => eventTypes.has(call[0])); const removals = remove.mock.calls.filter(call => eventTypes.has(call[0]));
  expect(additions.length).toBeGreaterThan(0); expect(removals).toHaveLength(additions.length);
  for (const [name, listener, capture] of additions) expect(removals.some(call => call[0] === name && call[1] === listener && call[2] === capture)).toBe(true);
  expect(document.querySelector(".block-handles")).toBeNull(); expect(document.querySelector(".block-drop-indicator")).toBeNull();
  expect(document.querySelector(".block-selection-layer")).toBeNull(); expect(document.querySelector(".block-selection-status")).toBeNull();
});
it("focuses the selected root atom instead of the next paragraph and disposes on document destruction", async () => {
  const f = await open("# Title\n\n***\n\nAfter\n");
  f.editor.view.dispatch(f.editor.state.tr.setSelection(NodeSelection.create(f.editor.state.doc, f.start(1))));
  f.handles.refresh(); expect(f.control("Move divider")).toBeDefined();
  expect(f.handles.focus()).toBe(true); f.control("Move down").click();
  expect(await f.saved()).toBe("# Title\n\nAfter\n\n***\n");
  expect(f.editor.state.selection instanceof NodeSelection).toBe(true);
  f.ydoc.destroy(); expect(document.querySelector(".block-handles")).toBeNull();
});
it("hides the single hovered gutter after leaving its own portal when the editor is unfocused", async () => {
  const f = await open(); const p = f.editor.view.dom.querySelector("p"); if (!p) throw new Error("missing paragraph");
  p.dispatchEvent(new MouseEvent("pointermove", { bubbles: true })); expect(f.group.hidden).toBe(false);
  f.group.dispatchEvent(new MouseEvent("pointerleave", { relatedTarget: document.body })); expect(f.group.hidden).toBe(true);
});
it("rechecks host source mode and native view editability, and cancels a drag after source-equal generation drift", async () => {
  let richMode = true; const f = await open(undefined, { canInteract: () => richMode });
  f.editor.commands.setTextSelection(f.start(2) + 1); f.handles.focus(); const button = f.control("Move up"); const before = await f.saved();
  richMode = false; button.click(); expect(await f.saved()).toBe(before); expect(f.handles.focus()).toBe(false);
  richMode = true; f.handles.focus(); f.editor.view.setProps({ editable: () => false }); button.click(); expect(await f.saved()).toBe(before);
  f.editor.view.setProps({ editable: () => true }); f.handles.refresh();
  f.control("Move paragraph").dispatchEvent(pointer("pointerdown", 20, 20));
  const root = f.ydoc.getXmlFragment(PROSEMIRROR_ROOT).get(2);
  if (!(root instanceof XmlElement)) throw new Error("missing real root");
  const text = root.get(0); if (!(text instanceof XmlText)) throw new Error("missing real text");
  f.ydoc.transact(() => { const value = text.toString(); text.delete(0, text.length); text.insert(0, value); }, "source-equal-drag-drift");
  document.dispatchEvent(pointer("pointerup", 200, 400)); expect(await f.saved()).toBe(before);
  expect(f.group.hidden).toBe(true); expect(document.querySelector<HTMLElement>(".block-drop-indicator")?.hidden).toBe(true);
});
it("focuses the explanatory menu when the sole body root has no available movement boundary", async () => {
  const f = await open("# Title\n\nOnly body\n"); f.editor.commands.setTextSelection(f.start(1) + 1);
  expect(f.handles.focus()).toBe(true); expect(f.control("Move up").disabled).toBe(true); expect(f.control("Move down").disabled).toBe(true);
  expect(document.activeElement).toBe(f.menu);
  f.menu.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true })); expect(f.editor.view.hasFocus()).toBe(true);
});
it("shows the already-focused body root when mounted and restores touch actions after waiting readiness recovers", async () => {
  const f = await open(); f.handles.destroy(); f.editor.commands.setTextSelection(f.start(2) + 1); f.editor.view.focus();
  const connection = createConnectionStatus(); connection.set({ connected: true, synced: true, pending: 0 });
  const handles = mountBlockHandles({ editor: f.editor, document: f.ydoc, panel: f.panel, noteKey: "focused-mount", connection }); cleanups.push(handles.destroy);
  const group = document.querySelector<HTMLElement>(".block-handles"); expect(group?.hidden).toBe(false);
  f.panel.dataset["body"] = "waiting"; await Promise.resolve(); expect(group?.hidden).toBe(true);
  delete f.panel.dataset["body"]; await Promise.resolve(); expect(group?.hidden).toBe(false);
  connection.set({ connected: false, synced: false, pending: 0 }); expect(group?.hidden).toBe(true);
  connection.set({ connected: true, synced: true, pending: 0 }); expect(group?.hidden).toBe(false);
});
it("keeps the handles steady while a typed change awaits acknowledgement, but refuses moves until it lands", async () => {
  // Every keystroke is briefly one unsent update. Hiding the group for that round trip made
  // ⋯ flicker on each key; the §8.4 refusal belongs at invocation, not in visibility.
  const f = await open(); f.handles.destroy(); f.editor.commands.setTextSelection(f.start(2) + 1); f.editor.view.focus();
  const connection = createConnectionStatus(); connection.set({ connected: true, synced: true, pending: 0 });
  const handles = mountBlockHandles({ editor: f.editor, document: f.ydoc, panel: f.panel, noteKey: "typing-round-trip", connection }); cleanups.push(handles.destroy);
  const group = Array.from(document.querySelectorAll<HTMLElement>(".block-handles")).at(-1);
  expect(group?.hidden).toBe(false);
  const typed = (): void => { connection.set({ connected: true, synced: true, pending: 1 }); };
  f.ydoc.on("update", typed);
  f.editor.commands.insertContent("x");
  f.ydoc.off("update", typed);
  const seen = [group?.hidden];
  const before = await f.saved();
  expect(handles.move("up")).toBe(false);
  expect(await f.saved()).toBe(before);
  seen.push(group?.hidden);
  connection.set({ connected: true, synced: true, pending: 0 });
  seen.push(group?.hidden);
  expect(seen).toEqual([false, false, false]);
  expect(handles.move("up")).toBe(true);
});
function key(f: Awaited<ReturnType<typeof open>>, value: string, shiftKey = false): KeyboardEvent {
  const event = new KeyboardEvent("keydown", { key: value, shiftKey, bubbles: true, cancelable: true });
  f.editor.view.dom.dispatchEvent(event); return event;
}
function selectTextBlocks(f: Awaited<ReturnType<typeof open>>, first: string, count = 1): void {
  let pos: number | undefined;
  f.editor.state.doc.descendants((node, start) => { if (pos === undefined && node.isText && node.text?.trim() === first) pos = start; });
  if (pos === undefined) f.editor.state.doc.descendants((node, start) => { if (pos === undefined && node.isText && node.text?.startsWith(first)) pos = start; });
  if (pos === undefined) throw new Error(`missing selected text ${first}`);
  f.editor.commands.setTextSelection(pos); key(f, "Escape");
  for (let i = 1; i < count; i++) key(f, "ArrowDown", true);
}
it.each(["Delete", "Backspace"])("%s deletes highlighted paragraphs as complete blocks and is undoable", async value => {
  const f = await open(); selectTextBlocks(f, "Alpha", 2);
  expect(key(f, value).defaultPrevented).toBe(true);
  expect(await f.saved()).toBe("# Title\n\nGamma\n");
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
  f.editor.commands.keyboardShortcut("Mod-z"); expect(await f.saved()).toBe("# Title\n\nAlpha\n\nBeta\n\nGamma\n");
});
it("deleting the entire highlighted body preserves the title and an editable empty paragraph", async () => {
  const f = await open(); selectTextBlocks(f, "Alpha", 3); key(f, "Delete");
  expect(f.editor.getJSON()).toMatchObject({ content: [{ type: "heading", content: [{ text: "Title" }] }, { type: "paragraph" }] });
});
it("Delete removes only selected list items, preserving neighbouring task metadata and list structure", async () => {
  const initial = "# Title\n\n- [ ] Keep 📅 2026-10-20\n- [x] Remove ✅ 2026-10-19\n- Last\n\nAfter\n";
  const f = await open(initial); selectTextBlocks(f, "Remove"); key(f, "Delete");
  expect(await f.saved()).toBe("# Title\n\n- [ ] Keep 📅 2026-10-20\n- Last\n\nAfter\n");
});
it("Delete spans selected list items and paragraphs without merging unrelated text", async () => {
  const f = await open("# Title\n\nBefore\n\n- A\n- B\n\nMiddle\n\nAfter\n"); selectTextBlocks(f, "B", 2); key(f, "Delete");
  expect(await f.saved()).toBe("# Title\n\nBefore\n\n- A\n\nAfter\n");
});
it("Delete removes an explicit highlighted line with its separator", async () => {
  const f = await open("# Title\n\nFirst\\\nSecond\\\nThird\n");
  vi.spyOn(f.editor.view, "coordsAtPos").mockReturnValue({ left: 100, right: 120, top: 100, bottom: 120 });
  selectTextBlocks(f, "Second"); key(f, "Delete");
  expect(await f.saved()).toBe("# Title\n\nFirst\\\nThird\n");
});
it.each(["-", "1."])("Tab and Shift+Tab move a highlighted %s list range as one undoable group", async marker => {
  const initial = `# Title\n\n${marker} Parent\n${marker} Alpha\n${marker} Beta\n${marker} Last\n`;
  const f = await open(initial); selectTextBlocks(f, "Alpha", 2);
  expect(key(f, "Tab").defaultPrevented).toBe(true);
  const list = f.editor.state.doc.child(1);
  expect(list.firstChild?.child(1).textContent).toBe("AlphaBeta");
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("2 blocks selected");
  expect(key(f, "Tab", true).defaultPrevented).toBe(true); expect(await f.saved()).toBe(initial);
  f.editor.commands.keyboardShortcut("Mod-z"); expect(f.editor.state.doc.child(1).firstChild?.child(1).textContent).toBe("AlphaBeta");
});
it("Tab and Shift+Tab preserve selected task statuses, dates and priorities", async () => {
  const initial = "# Title\n\n- [ ] Parent\n- [x] Alpha 📅 2026-10-20 ⏫ ✅ 2026-10-19\n- [ ] Beta\n";
  const f = await open(initial); const canonical = await f.saved(); selectTextBlocks(f, "Alpha", 2); key(f, "Tab");
  expect(f.editor.state.doc.child(1).firstChild?.child(1).firstChild?.attrs).toMatchObject({ status: "done", due: "2026-10-20", priority: "high", done: "2026-10-19" });
  key(f, "Tab", true); expect(await f.saved()).toBe(canonical);
});
it("Tab retains complete highlighted items with nested children so Shift+Tab lifts the whole group", async () => {
  const initial = "# Title\n\n- Parent\n- Alpha\n  - Child\n- Beta\n  - Last child\n- After\n";
  const f = await open(initial); const before = await f.saved(); selectTextBlocks(f, "Alpha", 2); key(f, "Tab");
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("2 blocks selected");
  key(f, "Tab", true); expect(await f.saved()).toBe(before);
});
it("unsupported block indentation is consumed without partial edits or losing the highlighted range", async () => {
  const f = await open(); selectTextBlocks(f, "Alpha", 2); const before = await f.saved();
  expect(key(f, "Tab").defaultPrevented).toBe(true); expect(await f.saved()).toBe(before);
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("2 blocks selected");
});
it("Shift+Tab never drops task metadata by lifting top-level task items into paragraphs", async () => {
  const initial = "# Title\n\n- [x] Alpha 📅 2026-10-20\n- [ ] Beta\n";
  const f = await open(initial); selectTextBlocks(f, "Alpha", 2);
  expect(key(f, "Tab", true).defaultPrevented).toBe(true); expect(await f.saved()).toBe(initial);
});
it("selects complete blocks separately from text, extends/shrinks with Shift arrows and keeps the range after moving", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 2);
  expect(key(f, "Escape").defaultPrevented).toBe(true);
  expect(f.editor.state.selection.empty).toBe(true);
  key(f, "ArrowDown", true);
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("2 blocks selected");
  key(f, "ArrowUp", true);
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("1 block selected");
  key(f, "ArrowDown", true);
  expect(f.handles.move("down")).toBe(true);
  expect(await f.saved()).toBe("# Title\n\nGamma\n\nAlpha\n\nBeta\n");
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("2 blocks selected");
  expect(f.control("Move 2 blocks")).toBeDefined();
  key(f, "Escape"); expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
});
it("exposes select and extend actions for touch without selecting a protected title", async () => {
  const f = await open(); f.editor.commands.setTextSelection(2);
  expect(key(f, "Escape").defaultPrevented).toBe(false);
  f.editor.commands.setTextSelection(f.start(1) + 2); f.handles.focus();
  f.control("Select block").click();
  f.handles.focus(); f.control("Extend selection down").click();
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("2 blocks selected");
  f.handles.focus(); f.control("Clear block selection").click();
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
});
it("clears selection on typing, a text pointer gesture, composition, document changes and outside focus", async () => {
  const f = await open();
  const select = (): void => { f.editor.commands.setTextSelection(f.start(1) + 2); key(f, "Escape"); key(f, "ArrowDown", true); };
  select(); key(f, "a"); expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
  select(); f.editor.view.dom.querySelector("p")?.dispatchEvent(pointer("pointerdown", 120, 170));
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
  select(); f.editor.view.dom.dispatchEvent(new Event("compositionstart", { bubbles: true }));
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
  f.editor.view.dom.dispatchEvent(new Event("compositionend", { bubbles: true }));
  select(); f.editor.view.dispatch(f.editor.state.tr.insertText("x", f.start(3) + 1));
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
  select(); const outside = document.createElement("button"); document.body.append(outside); outside.focus(); outside.remove();
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
});
it("invalidates a selected range when connection, peer or host readiness changes", async () => {
  const connection = createConnectionStatus(); connection.set({ connected: true, synced: true, pending: 0 });
  const f = await open(undefined, { connection }); f.editor.commands.setTextSelection(f.start(1) + 2);
  key(f, "Escape"); key(f, "ArrowDown", true); const before = await f.saved();
  connection.set({ connected: false, synced: false, pending: 0 });
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
  expect(f.handles.move("down")).toBe(false); expect(await f.saved()).toBe(before);
  connection.set({ connected: true, synced: true, pending: 0 }); key(f, "Escape");
  f.panel.dataset["body"] = "waiting"; await Promise.resolve();
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
});
it("retains the moved range through its own pending acknowledgement while refusing further writes", async () => {
  const connection = createConnectionStatus(); connection.set({ connected: true, synced: true, pending: 0 });
  const f = await open(undefined, { connection }); f.editor.commands.setTextSelection(f.start(1) + 2);
  key(f, "Escape"); key(f, "ArrowDown", true);
  const pending = (): void => { connection.set({ connected: true, synced: true, pending: 1 }); };
  f.ydoc.on("update", pending);
  expect(f.handles.move("down")).toBe(true); const moved = await f.saved();
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(true);
  expect(f.handles.move("up")).toBe(false); expect(await f.saved()).toBe(moved);
  f.ydoc.off("update", pending); connection.set({ connected: true, synced: true, pending: 0 });
  expect(f.control("Move 2 blocks")).toBeDefined();
  key(f, "ArrowUp", true); expect(document.querySelector(".block-selection-status")?.textContent).toContain("1 block selected");
  key(f, "Escape"); expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
});
it("margin marquee selects full rows, Shift-click extends them and cancel removes the marquee", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 2);
  vi.spyOn(f.panel, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 700, 600));
  for (let i = 0; i < 4; i++) {
    const el = f.editor.view.nodeDOM(f.start(i)); if (!(el instanceof HTMLElement)) throw new Error("missing row DOM");
    vi.spyOn(el, "getBoundingClientRect").mockReturnValue(new DOMRect(100, 50 + i * 100, 500, 40));
  }
  vi.spyOn(f.editor.view, "posAtCoords").mockImplementation(coords => ({ pos: f.start(coords.top < 200 ? 1 : coords.top < 300 ? 2 : 3) + 1, inside: -1 }));
  const down = pointer("pointerdown", 80, 145); f.editor.view.dom.dispatchEvent(down); expect(down.defaultPrevented).toBe(true);
  document.dispatchEvent(pointer("pointermove", 200, 280));
  await new Promise<void>(resolve => window.requestAnimationFrame(() => resolve()));
  expect(document.querySelectorAll(".block-selection-highlight")).toHaveLength(2);
  expect(document.querySelector(".block-selection-marquee")).not.toBeNull();
  document.dispatchEvent(pointer("pointerup", 200, 280));
  expect(document.querySelector(".block-selection-marquee")).toBeNull();
  const shift = pointer("pointerdown", 150, 370); Object.defineProperty(shift, "shiftKey", { value: true });
  f.editor.view.dom.querySelector("p")?.dispatchEvent(shift);
  expect(document.querySelectorAll(".block-selection-highlight")).toHaveLength(3);
  f.editor.view.dom.dispatchEvent(pointer("pointerdown", 80, 145)); document.dispatchEvent(pointer("pointermove", 200, 280));
  document.dispatchEvent(new Event("pointercancel"));
  expect(document.querySelectorAll(".block-selection-highlight, .block-selection-marquee")).toHaveLength(0);
});
it("scrolling during a marquee keeps its start on the content row and extends the range", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 2);
  let scrolled = 0;
  const box = (left: number, top: number, width: number, height: number) => () => new DOMRect(left, top - scrolled, width, height);
  vi.spyOn(f.panel, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 700, 600));
  vi.spyOn(f.editor.view.dom, "getBoundingClientRect").mockImplementation(box(100, 0, 500, 400));
  for (let i = 0; i < 4; i++) {
    const el = f.editor.view.nodeDOM(f.start(i)); if (!(el instanceof HTMLElement)) throw new Error("missing row DOM");
    vi.spyOn(el, "getBoundingClientRect").mockImplementation(box(100, 50 + i * 100, 500, 40));
  }
  vi.spyOn(f.editor.view, "posAtCoords").mockImplementation(() => ({ pos: f.start(2) + 1, inside: -1 }));
  const frame = () => new Promise<void>(resolve => window.requestAnimationFrame(() => resolve()));
  f.editor.view.dom.dispatchEvent(pointer("pointerdown", 400, 245));
  document.dispatchEvent(pointer("pointermove", 400, 280)); await frame();
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("1 block selected");
  // why: a wheel scroll while the button is held moves content under a still pointer.
  scrolled = 200; document.dispatchEvent(new Event("scroll")); await frame();
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("2 blocks selected");
  document.dispatchEvent(pointer("pointerup", 400, 280));
});
it.each([
  { x: 80, label: "the left margin beside a line start" },
  { x: 400, label: "blank space after a short line" },
])("Shift-press in $label without a block selection is left to native text extension", async ({ x }) => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 1);
  vi.spyOn(f.panel, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 700, 600));
  for (let i = 0; i < 4; i++) {
    const el = f.editor.view.nodeDOM(f.start(i)); if (!(el instanceof HTMLElement)) throw new Error("missing row DOM");
    vi.spyOn(el, "getBoundingClientRect").mockReturnValue(new DOMRect(100, 50 + i * 100, 500, 40));
  }
  vi.spyOn(f.editor.view, "posAtCoords").mockImplementation(coords => ({ pos: f.start(coords.top < 200 ? 1 : coords.top < 300 ? 2 : 3) + 1, inside: -1 }));
  const before = f.editor.state.selection.head;
  const down = pointer("pointerdown", x, 270); Object.defineProperty(down, "shiftKey", { value: true });
  f.editor.view.dom.dispatchEvent(down);
  document.dispatchEvent(pointer("pointermove", x, 370));
  await new Promise<void>(resolve => window.requestAnimationFrame(() => resolve()));
  document.dispatchEvent(pointer("pointerup", x, 370));
  expect({ prevented: down.defaultPrevented, head: f.editor.state.selection.head, overlays: document.querySelectorAll(".block-selection-highlight, .block-selection-marquee").length })
    .toEqual({ prevented: false, head: before, overlays: 0 });
});

it.each([
  { x: 400, reverse: false, gap: false, label: "blank space inside a paragraph" },
  { x: 650, reverse: false, gap: false, label: "the right margin without crossing back over text" },
  { x: 80, reverse: false, gap: false, label: "the left margin without crossing over text" },
  { x: 400, reverse: true, gap: false, label: "blank space dragged upwards" },
  { x: 400, reverse: false, gap: true, label: "a gap between paragraphs at a block boundary" },
])("selects rows from $label and keeps the grabber hidden until release", async ({ x, reverse, gap }) => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 2);
  vi.spyOn(f.panel, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 700, 600));
  for (let i = 0; i < 4; i++) {
    const el = f.editor.view.nodeDOM(f.start(i)); if (!(el instanceof HTMLElement)) throw new Error("missing row DOM");
    vi.spyOn(el, "getBoundingClientRect").mockReturnValue(new DOMRect(100, 50 + i * 100, 500, 40));
  }
  const createRange = document.createRange.bind(document);
  vi.spyOn(document, "createRange").mockImplementation(() => {
    const range = createRange();
    // why: jsdom has no glyph geometry; the real-browser regression supplies that boundary.
    Object.defineProperty(range, "getClientRects", { value: () => [new DOMRect(100, 150, 55, 40), new DOMRect(100, 250, 45, 40)] });
    return range;
  });
  vi.spyOn(f.editor.view, "posAtCoords").mockImplementation(coords => ({ pos: f.start(coords.top < 200 ? 1 : 2) + (gap || coords.left < 100 ? 0 : 1), inside: -1 }));
  const startY = gap ? 145 : reverse ? 280 : 160; const endY = reverse ? 160 : 280;
  const row = f.editor.view.dom.querySelectorAll("p")[reverse ? 1 : 0]; if (!row) throw new Error("missing paragraph");
  (gap ? f.editor.view.dom : row).dispatchEvent(pointer("pointerdown", x, startY));
  document.dispatchEvent(pointer("pointermove", x + 2, endY));
  await new Promise<void>(resolve => window.requestAnimationFrame(() => resolve()));
  expect(document.querySelectorAll(".block-selection-highlight")).toHaveLength(2);
  expect(f.group.hidden).toBe(true);
  document.dispatchEvent(pointer("pointerup", x + 2, endY));
  expect(document.querySelector(".block-selection-marquee")).toBeNull();
  expect(f.group.hidden).toBe(false);
  expect(f.control("Move 2 blocks")).toBeDefined();
  expect(await f.saved()).toBe("# Title\n\nAlpha\n\nBeta\n\nGamma\n");
});

it("does not intercept a drag on rendered text inside a paragraph", async () => {
  const f = await open();
  const row = f.editor.view.dom.querySelector("p"); if (!row) throw new Error("missing paragraph");
  vi.spyOn(row, "getBoundingClientRect").mockReturnValue(new DOMRect(100, 150, 500, 40));
  vi.spyOn(f.editor.view, "posAtCoords").mockReturnValue({ pos: f.start(1) + 2, inside: -1 });
  const createRange = document.createRange.bind(document);
  vi.spyOn(document, "createRange").mockImplementation(() => {
    const range = createRange();
    Object.defineProperty(range, "getClientRects", { value: () => [new DOMRect(100, 150, 55, 40)] });
    return range;
  });
  const down = pointer("pointerdown", 120, 170); row.dispatchEvent(down);
  document.dispatchEvent(pointer("pointermove", 150, 180));
  expect(down.defaultPrevented).toBe(false);
  expect(document.querySelector(".block-selection-marquee")).toBeNull();
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(false);
});

it("hides the grabber for native text highlighting and restores it for a collapsed caret", async () => {
  const f = await open();
  f.editor.commands.setTextSelection({ from: f.start(1) + 1, to: f.start(1) + 4 });
  f.handles.refresh();
  await new Promise<void>(resolve => window.requestAnimationFrame(() => resolve()));
  expect(f.group.hidden).toBe(true);
  // Keyboard access to movement remains available while the floating grabber is hidden.
  expect(f.handles.focus()).toBe(true);
  expect(f.menu.hidden).toBe(false);
  f.menu.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
  f.editor.commands.setTextSelection(f.start(1) + 2);
  f.handles.refresh();
  await new Promise<void>(resolve => window.requestAnimationFrame(() => resolve()));
  expect(f.group.hidden).toBe(false);
});
it("keeps selected rows visible above the bottom-pinned mobile toolbar", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 2);
  vi.spyOn(f.panel, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 700, 600));
  for (let i = 0; i < 4; i++) {
    const el = f.editor.view.nodeDOM(f.start(i)); if (!(el instanceof HTMLElement)) throw new Error("missing root DOM");
    vi.spyOn(el, "getBoundingClientRect").mockReturnValue(new DOMRect(100, 50 + i * 100, 500, 40));
  }
  const controls = document.createElement("div"); controls.className = "editor-controls"; f.panel.append(controls);
  vi.spyOn(controls, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 550, 700, 50));
  key(f, "Escape"); key(f, "ArrowDown", true);
  expect(document.querySelectorAll(".block-selection-highlight")).toHaveLength(2);
  expect(document.querySelector<HTMLElement>(".block-selection-layer")?.style.top).toBe("0px");
  expect(document.querySelector<HTMLElement>(".block-selection-layer")?.style.height).toBe("550px");
});

function transfer(f: Awaited<ReturnType<typeof open>>, type: "cut" | "copy" | "paste", data = new Map<string, string>()): { event: Event; data: Map<string, string> } {
  const event = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperty(event, "clipboardData", { value: {
    clearData: () => data.clear(), setData: (kind: string, value: string) => { data.set(kind, value); }, getData: (kind: string) => data.get(kind) ?? "",
  } });
  f.editor.view.dom.dispatchEvent(event);
  return { event, data };
}

it.each([{ metaKey: true }, { ctrlKey: true }])("cuts the complete highlighted range after its modifier shortcut and pastes into another note (%j)", async modifier => {
  const source = await open("# Source\n\nBefore\n\n**Alpha** ✨\n\nملاحظات Beta\n\nAfter\n");
  selectTextBlocks(source, "Alpha", 2);
  source.editor.view.dom.dispatchEvent(new KeyboardEvent("keydown", { key: "x", ...modifier, bubbles: true, cancelable: true }));
  const { event, data } = transfer(source, "cut");
  expect(event.defaultPrevented).toBe(true);
  expect(data.get("text/plain")).toBe("Alpha ✨\n\nملاحظات Beta");
  expect(await source.saved()).toBe("# Source\n\nBefore\n\nAfter\n");
  const destination = await open("# Destination\n\nHere\n");
  destination.editor.commands.setTextSelection(destination.start(1) + 1);
  transfer(destination, "paste", data);
  expect(await destination.saved()).toBe("# Destination\n\n**Alpha** ✨\n\nملاحظات Beta\n\nHere\n");
  source.editor.commands.keyboardShortcut("Mod-z");
  expect(await source.saved()).toBe("# Source\n\nBefore\n\n**Alpha** ✨\n\nملاحظات Beta\n\nAfter\n");
});

it("copies highlighted blocks without removing them or losing their highlight", async () => {
  const f = await open(); const before = await f.saved(); selectTextBlocks(f, "Alpha", 2);
  f.editor.view.dom.dispatchEvent(new KeyboardEvent("keydown", { key: "c", metaKey: true, bubbles: true }));
  const copied = transfer(f, "copy");
  expect(copied.data.get("text/plain")).toBe("Alpha\n\nBeta");
  expect(await f.saved()).toBe(before);
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(true);
});

it("cuts native multi-paragraph text and preserves its marks when pasted into another note", async () => {
  const f = await open("# Source\n\n**Alpha**\n\nBeta\n\nAfter\n");
  f.editor.commands.setTextSelection({ from: f.start(1) + 1, to: f.start(2) + 1 + "Beta".length });
  const { data } = transfer(f, "cut");
  expect(data.get("text/plain")).toBe("Alpha\n\nBeta");
  expect(await f.saved()).not.toContain("Alpha");
  const next = await open("# Destination\n\nHere\n");
  next.editor.commands.setTextSelection(next.start(1) + 1);
  transfer(next, "paste", data);
  expect(await next.saved()).toContain("**Alpha**\n\nBeta");
});

it.each(["text/html", "text/plain", "application/x-memberberry-slice"])("does not remove selected blocks when clipboard writing %s fails", async mime => {
  const f = await open(); const initial = await f.saved(); selectTextBlocks(f, "Alpha", 2);
  const event = new Event("cut", { bubbles: true, cancelable: true });
  Object.defineProperty(event, "clipboardData", { value: {
    clearData: () => undefined,
    setData: (type: string) => { if (type === mime) throw new Error("clipboard denied"); },
  } });
  f.editor.view.dom.dispatchEvent(event);
  expect(event.defaultPrevented).toBe(true);
  expect(await f.saved()).toBe(initial);
  expect(f.editor.view.dom.classList.contains("has-block-selection")).toBe(true);
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("Nothing was cut");
});

it("does not cut selected blocks when the clipboard is unavailable", async () => {
  const f = await open(); const before = await f.saved(); selectTextBlocks(f, "Alpha", 2);
  const event = new Event("cut", { bubbles: true, cancelable: true }); f.editor.view.dom.dispatchEvent(event);
  expect(event.defaultPrevented).toBe(true);
  expect(await f.saved()).toBe(before);
});

it.each([
  "# Source\n\nBefore\n\n- **Alpha**\n  - Child\n- [x] Beta 📅 2026-10-20 ⏫ ✅ 2026-10-19\n\nAfter\n",
  "# Source\n\nBefore\n\n7. **Alpha**\n1. Beta\n\nAfter\n",
  "# Source\n\nFirst\\\n**Alpha**\\\nBeta\\\nLast\n",
])("cuts and pastes structural list/line contents without dropping metadata (%s)", async initial => {
  const source = await open(initial);
  if (initial.includes("\\\n")) vi.spyOn(source.editor.view, "coordsAtPos").mockReturnValue({ left: 100, right: 120, top: 100, bottom: 120 });
  selectTextBlocks(source, "Alpha", 2);
  const copied = transfer(source, "cut");
  const destination = await open("# Destination\n\nHere\n");
  destination.editor.commands.setTextSelection(destination.start(1) + 1);
  transfer(destination, "paste", copied.data);
  const pasted = await destination.saved();
  expect(pasted).toContain("**Alpha**"); expect(pasted).toContain("Beta");
  if (initial.includes("Child")) {
    expect(pasted).toContain("Child");
    let taskAttrs: unknown;
    destination.editor.state.doc.descendants(node => { if (node.type.name === "task_item") taskAttrs = node.attrs; });
    expect(taskAttrs).toMatchObject({ status: "done", due: "2026-10-20", priority: "high", done: "2026-10-19" });
  }
  expect(await source.saved()).not.toContain("Alpha");
  expect(await source.saved()).not.toContain("Beta");
});

it.each(["readonly", "waiting", "disconnected"])("never cuts a stale highlighted range after its editor becomes %s", async change => {
  const connection = createConnectionStatus(); connection.set({ connected: true, synced: true, pending: 0 });
  const f = await open(undefined, { connection }); const before = await f.saved(); selectTextBlocks(f, "Alpha", 2);
  if (change === "readonly") f.editor.setEditable(false);
  else if (change === "waiting") f.panel.dataset["body"] = "waiting";
  else connection.set({ connected: false, synced: false, pending: 0 });
  transfer(f, "cut");
  expect(await f.saved()).toBe(before);
});

it("pairs copy/cut/paste capture listeners and ignores clipboard events after teardown", async () => {
  const f = await open(); f.handles.destroy();
  const add = vi.spyOn(f.editor.view.dom, "addEventListener"), remove = vi.spyOn(f.editor.view.dom, "removeEventListener");
  const handles = mountBlockHandles({ editor: f.editor, document: f.ydoc, panel: f.panel, noteKey: "clipboard-teardown" });
  f.editor.commands.setTextSelection(f.start(1) + 1); key(f, "Escape"); key(f, "ArrowDown", true);
  handles.destroy();
  const additions = add.mock.calls.filter(([type]) => ["copy", "cut", "paste"].includes(type));
  expect(additions).toHaveLength(3);
  for (const [type, listener, capture] of additions) expect(remove.mock.calls.some(call => call[0] === type && call[1] === listener && call[2] === capture)).toBe(true);
  const copied = transfer(f, "cut"); expect(copied.data.size).toBe(0);
  expect(await f.saved()).toBe("# Title\n\nAlpha\n\nBeta\n\nGamma\n");
});

it("keeps a native cut from deleting a selection changed during clipboard writing", async () => {
  const f = await open(); f.editor.commands.setTextSelection({ from: f.start(1) + 1, to: f.start(1) + 6 });
  const before = await f.saved(), data = new Map<string, string>();
  const event = new Event("cut", { bubbles: true, cancelable: true });
  Object.defineProperty(event, "clipboardData", { value: {
    clearData: () => data.clear(),
    setData: (type: string, value: string) => {
      data.set(type, value);
      f.editor.commands.setTextSelection({ from: f.start(2) + 1, to: f.start(2) + 5 });
    },
  } });
  f.editor.view.dom.dispatchEvent(event);
  expect(data.get("text/plain")).toBe("Alpha");
  expect(await f.saved()).toBe(before);
});

it("refuses incompatible pasted fragments without changing the destination", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 1); const before = await f.saved();
  const data = new Map([["application/x-memberberry-slice", '{"version":9999,"slice":{}}']]);
  expect(transfer(f, "paste", data).event.defaultPrevented).toBe(true);
  expect(await f.saved()).toBe(before);
  expect(document.querySelector(".block-selection-status")?.textContent).toContain("Nothing was pasted");
});

it("leaves ordinary external plain-text paste working", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 1);
  const data = new Map([["text/plain", "External 🌍 "]]);
  transfer(f, "paste", data);
  expect(await f.saved()).toContain("External 🌍 Alpha");
});

it("allows copying native read-only text but never pastes into that note", async () => {
  const f = await open(); f.editor.commands.setTextSelection({ from: f.start(1) + 1, to: f.start(1) + 6 });
  f.editor.setEditable(false); const before = await f.saved();
  const copied = transfer(f, "copy");
  expect(copied.data.get("text/plain")).toBe("Alpha");
  transfer(f, "cut"); transfer(f, "paste", copied.data);
  expect(await f.saved()).toBe(before);
});

it("rejects pasted task metadata that the Rust codec cannot materialize without touching the note", async () => {
  const f = await open(); f.editor.commands.setTextSelection(f.start(1) + 1); const before = await f.saved();
  const data = new Map([["application/x-memberberry-slice", JSON.stringify({ version: SCHEMA_VERSION, slice: { content: [{ type: "bullet_list", content: [{ type: "task_item", attrs: { status: "todo", due: "not-a-date" }, content: [{ type: "paragraph", content: [{ type: "text", text: "Invalid date" }] }] }] }] } })]]);
  transfer(f, "paste", data);
  expect(f.editor.state.doc.textContent).toBe("TitleAlphaBetaGamma");
  expect(await f.saved()).toBe(before);
});
