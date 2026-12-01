/** Generated-schema-safe editor commands and Markdown input rules. */

import { Extension, InputRule, markInputRule, textblockTypeInputRule, wrappingInputRule, type Editor } from "@tiptap/core";
import { TextSelection } from "@tiptap/pm/state";
import { liftListItem, sinkListItem, splitListItem } from "@tiptap/pm/schema-list";
import { parseNaturalDate, toggledTaskAttributes, type TaskPriority } from "./task-metadata.js";
import type { EmojiEntry } from "../notes.js";
import { insertTable } from "./tables.js";
import { MERMAID_ENTER } from "./mermaid-view.js";

export type BlockKind = "paragraph" | "heading" | "bullet_list" | "ordered_list" | "task_item" | "blockquote" | "callout" | "code_block" | "divider" | "table";

/** Input rules required by M3. Their node names are pinned by `schema.json`. */
export const memberberryInputRules = Extension.create({
  name: "memberberryInputRules",
  addInputRules() {
    const { heading, bullet_list, ordered_list, blockquote } = this.editor.schema.nodes;
    const code = this.editor.schema.marks["code"];
    if (heading === undefined || bullet_list === undefined || blockquote === undefined) return [];
    return [
      textblockTypeInputRule({ find: /^(#{1,6})\s$/, type: heading, getAttributes: (match) => ({ level: match[1]?.length ?? 1 }) }),
      wrappingInputRule({ find: /^-\s$/, type: bullet_list }),
      ...(ordered_list === undefined ? [] : [wrappingInputRule({
        find: /^(\d{1,9})\.\s$/, type: ordered_list,
        getAttributes: (match) => ({ start: Number(match[1]) }),
        // why: preserve an explicitly restarted list instead of joining every adjacent list.
        joinPredicate: (match, before) => Number(before.attrs["start"]) + before.childCount === Number(match[1]),
      })]),
      wrappingInputRule({ find: /^>\s$/, type: blockquote }),
      codeFenceRule(),
      taskRule(),
      ...(code === undefined ? [] : [markInputRule({
        find: /(?<![\\`])`([^`\n]+)(?<!\\)`$/u, type: code,
      })]),
    ];
  },
  addKeyboardShortcuts() {
    const item = this.editor.schema.nodes["list_item"];
    const inList = (kind?: "bullet_list" | "ordered_list"): boolean => {
      const { $from } = this.editor.state.selection;
      for (let depth = $from.depth; depth > 1; depth -= 1) {
        if ($from.node(depth).type === item && (kind === undefined || $from.node(depth - 1).type.name === kind)) return true;
      }
      return false;
    };
    const apply = (command: ReturnType<typeof splitListItem>): boolean =>
      this.editor.isEditable && command(this.editor.state, this.editor.view.dispatch);
    return {
      Enter: () => {
        if (this.editor.isEditable && enterCodeFence(this.editor)) return true;
        if (this.editor.isEditable && exitClosingCodeFence(this.editor)) return true;
        if (item === undefined || !inList()) return false;
        const { $from } = this.editor.state.selection;
        // why: the list schema permits block*; generic splitBlock inserts a second
        // paragraph *inside* the item rather than a new sibling.
        if ($from.parent.content.size === 0) return apply(liftListItem(item));
        return apply(splitListItem(item));
      },
      Backspace: () => {
        if (!this.editor.isEditable) return false;
        const { state, view } = this.editor;
        const { $from, empty } = state.selection;
        const paragraph = state.schema.nodes["paragraph"];
        if (!empty || paragraph === undefined || $from.parent.type.name !== "code_block" || $from.parent.content.size !== 0) {
          return false;
        }
        const from = $from.before($from.depth);
        view.dispatch(state.tr.setNodeMarkup(from, paragraph, {}));
        return true;
      },
      Tab: () => item !== undefined && inList("bullet_list") && apply(sinkListItem(item)),
      "Shift-Tab": () => item !== undefined && inList("bullet_list") && apply(liftListItem(item)),
    };
  },
});

/** Converts a completed hashtag using the shared Rust parser, preserving Enter's paragraph break. */
export function tagInputRules(parse: (text: string) => string | undefined): Extension {
  return Extension.create({
    name: "memberberryTagInputRules",
    addInputRules() {
      return [new InputRule({
        find: /(?:^|\s)(#[^\s]+)\s$/,
        handler: ({ range, match, state, commands }) => {
          const candidate = match[1];
          if (candidate === undefined) return null;
          const name = parse(candidate);
          const tag = state.schema.nodes["tag"];
          if (name === undefined || tag === undefined) return null;
          const from = range.from + match[0].indexOf(candidate);
          if (state.doc.resolve(from).marks().some((mark) => mark.type.spec.code)) return null;
          if (match[0].endsWith("\n")) {
            state.tr.replaceWith(from, range.to, tag.create({ name }));
            commands.splitBlock();
          } else {
            state.tr.replaceWith(from, range.to, [tag.create({ name }), state.schema.text(" ")]);
          }
        },
      })];
    },
  });
}

/** Creates the offline shortcode-to-glyph input rule required by §11.3. */
export function emojiInputRules(catalog: readonly EmojiEntry[]): Extension {
  return Extension.create({
    name: "memberberryEmojiInputRules",
    addInputRules() {
      return [new InputRule({
        find: /:([a-z0-9_+\-]+):(?::(skin-tone-[2-6]):)?$/i,
        handler: ({ range, match, chain, state }) => {
          const glyph = resolveEmojiInput(catalog, match[1], match[2]);
          if (glyph !== undefined) chain().insertContentAt({ from: range.from, to: range.to }, glyph);
          else if (match[1] !== undefined && state.schema.nodes["emoji"] !== undefined) {
            chain().insertContentAt({ from: range.from, to: range.to }, { type: "emoji", attrs: { shortcode: match[1] } });
          }
        },
      })];
    },
  });
}

/** Resolves the editor's colon-delimited shortcode, preserving unknown custom names. */
export function resolveEmojiShortcode(
  catalog: readonly EmojiEntry[],
  shortcode: string | undefined,
): string | undefined {
  if (shortcode === undefined) return undefined;
  const normalized = shortcode.toLowerCase();
  return catalog.find((entry) => entry.shortcode === normalized || entry.aliases.includes(normalized))?.glyph;
}

/** Resolves a Unicode shortcode and its optional Fitzpatrick modifier. */
export function resolveEmojiInput(
  catalog: readonly EmojiEntry[],
  shortcode: string | undefined,
  tone: string | undefined,
): string | undefined {
  if (shortcode === undefined) return undefined;
  const normalized = shortcode.toLowerCase();
  const entry = catalog.find((candidate) => candidate.shortcode === normalized || candidate.aliases.includes(normalized));
  if (entry === undefined) return undefined;
  if (tone === undefined || !entry.supportsSkinTone) return entry.glyph;
  const toneNumber = Number(tone.at(-1));
  return Number.isInteger(toneNumber) && toneNumber >= 2 && toneNumber <= 6
    ? `${entry.glyph}${String.fromCodePoint(0x1f3fB + toneNumber - 2)}`
    : entry.glyph;
}

/** Inserts a generated block at the current selection. */
export function insertBlock(editor: Editor, kind: BlockKind): boolean {
  if (kind === "table") return insertTable(editor);
  const content = blockContent(kind);
  return editor.chain().focus().insertContent(content).run();
}

/** Changes the current text block into a heading of the requested level. */
export function setHeading(editor: Editor, level: number): boolean {
  return editor.chain().focus().setNode("heading", { level }).run();
}

/** Updates the selected task's priority. `null` removes the metadata. */
export function setTaskPriority(editor: Editor, priority: TaskPriority | null): boolean {
  return editor.chain().focus().updateAttributes("task_item", { priority }).run();
}

/** Updates the selected task's due date from a canonical or supported natural-language date. */
export function setTaskDue(editor: Editor, input: string, now?: Date): boolean {
  const parsed = input.length === 0 ? null : parseNaturalDate(input, now);
  if (input.length > 0 && parsed === null) return false;
  return editor.chain().focus().updateAttributes("task_item", { due: parsed?.value ?? null }).run();
}

/** Toggles task completion and writes today's completion date as required by SPEC.md §10.2. */
export function toggleTask(editor: Editor, now?: Date): boolean {
  // Shared with the inline checkbox in `task-view.ts`: two ways to complete a task that
  // disagreed about the `✅` date would be two different documents on disk.
  return editor.chain().focus().updateAttributes("task_item", toggledTaskAttributes(editor.getAttributes("task_item"), now)).run();
}

/** Applies `/due tomorrow` and `/priority high` directly to the selected task. */
export function runTaskSlashCommand(editor: Editor, query: string, now?: Date): boolean | null {
  const due = /^due\s+(.+)$/i.exec(query);
  if (due?.[1] !== undefined) return setTaskDue(editor, due[1], now);
  const priority = /^priority\s+(lowest|low|medium|high|highest)$/i.exec(query);
  if (priority?.[1] !== undefined) return setTaskPriority(editor, priority[1].toLowerCase() as TaskPriority);
  return null;
}

function blockContent(kind: Exclude<BlockKind, "table">) {
  switch (kind) {
    case "paragraph": return { type: "paragraph" };
    case "heading": return { type: "heading", attrs: { level: 1 } };
    case "bullet_list": return { type: "bullet_list", content: [{ type: "list_item", content: [{ type: "paragraph" }] }] };
    case "ordered_list": return { type: "ordered_list", attrs: { start: 1 }, content: [{ type: "list_item", content: [{ type: "paragraph" }] }] };
    case "task_item": return { type: "bullet_list", content: [{ type: "task_item", attrs: { status: "todo", unknown: [] }, content: [{ type: "paragraph" }] }] };
    case "blockquote": return { type: "blockquote", content: [{ type: "paragraph" }] };
    case "callout": return { type: "callout", attrs: { kind: "note", fold: "none" }, content: [{ type: "callout_title" }, { type: "paragraph" }] };
    case "code_block": return { type: "code_block" };
    case "divider": return { type: "divider" };
  }
}

const CODE_FENCE_LINE = /^```([a-zA-Z0-9_+#.-]*)$/;

function codeFenceRule(): InputRule {
  // why: delete the matched fence text while converting so literal ``` never stays inside the block.
  return new InputRule({
    find: /^```([a-zA-Z0-9_+#.-]*)\s$/,
    handler: ({ state, range, match }) => {
      const codeBlock = state.schema.nodes["code_block"];
      if (codeBlock === undefined) return null;
      const $start = state.doc.resolve(range.from);
      if ($start.parent.type.name !== "paragraph") return null;
      if (!$start.node(-1).canReplaceWith($start.index(-1), $start.indexAfter(-1), codeBlock)) return null;
      const lang = match[1] !== undefined && match[1].length > 0 ? match[1] : null;
      state.tr.delete(range.from, range.to).setBlockType(range.from, range.from, codeBlock, { lang });
      if (lang?.toLowerCase() === "mermaid") state.tr.setMeta(MERMAID_ENTER, true);
    },
  });
}

/** Converts a bare ```` ``` ```` or ```` ```lang ```` paragraph into a code block on Enter. */
function enterCodeFence(editor: Editor): boolean {
  const { state, view } = editor;
  const { $from, empty } = state.selection;
  const codeBlock = state.schema.nodes["code_block"];
  if (!empty || codeBlock === undefined || $from.parent.type.name !== "paragraph") return false;
  const match = CODE_FENCE_LINE.exec($from.parent.textContent);
  if (match === null) return false;
  if (!$from.node(-1).canReplaceWith($from.index(-1), $from.indexAfter(-1), codeBlock)) return false;
  const before = $from.before($from.depth);
  const after = $from.after($from.depth);
  const lang = match[1] !== undefined && match[1].length > 0 ? match[1] : null;
  const tr = state.tr.replaceWith(before, after, codeBlock.create({ lang }));
  tr.setSelection(TextSelection.create(tr.doc, before + 1));
  if (lang?.toLowerCase() === "mermaid") tr.setMeta(MERMAID_ENTER, true);
  view.dispatch(tr.scrollIntoView());
  return true;
}

/** Exits a code block cleanly when the user types a closing ```` ``` ```` line and presses Enter. */
function exitClosingCodeFence(editor: Editor): boolean {
  const { state, view } = editor;
  const { $from, empty } = state.selection;
  const paragraph = state.schema.nodes["paragraph"];
  if (!empty || paragraph === undefined || $from.parent.type.name !== "code_block") return false;
  if ($from.parentOffset !== $from.parent.content.size) return false;
  const text = $from.parent.textContent;
  const lastBreak = text.lastIndexOf("\n");
  const lastLine = lastBreak === -1 ? text : text.slice(lastBreak + 1);
  if (lastLine !== "```") return false;
  const rawLang = typeof $from.parent.attrs["lang"] === "string" ? $from.parent.attrs["lang"].trim() : "";
  const lang = (rawLang.split(/\s+/u, 1)[0] ?? "").toLowerCase();
  if (lang === "markdown" || lang === "md") return false;
  const before = $from.before($from.depth);
  const after = $from.after($from.depth);
  const trimmed = lastBreak === -1 ? "" : text.slice(0, lastBreak);
  const updated = $from.parent.type.create(
    $from.parent.attrs,
    trimmed.length === 0 ? null : state.schema.text(trimmed),
  );
  const tr = state.tr.replaceWith(before, after, [updated, paragraph.create()]);
  tr.setSelection(TextSelection.create(tr.doc, before + updated.nodeSize + 1));
  view.dispatch(tr.scrollIntoView());
  return true;
}

function taskRule(): InputRule {
  return new InputRule({
    find: /^- \[ \] $/,
    handler: ({ state, range, commands }) => {
      const paragraph = state.selection.$from.parent;
      const list = state.schema.nodes["bullet_list"];
      const task = state.schema.nodes["task_item"];
      if (list === undefined || task === undefined || !paragraph.isTextblock) return;
      const item = task.create({ status: "todo", unknown: [] }, paragraph.type.create());
      const replacement = list.create(null, item);
      commands.command(({ tr, dispatch }) => {
        const from = state.selection.$from.before(state.selection.$from.depth);
        if (dispatch !== undefined) dispatch(tr.replaceWith(from, range.to, replacement));
        return true;
      });
    },
  });
}
