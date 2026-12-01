/** Bounded reorder for the explicitly limited single-editor-per-note scope. */
import type { Editor } from "@tiptap/core";
import type { Node as PMNode } from "@tiptap/pm/model";
import { EditorState, NodeSelection, Selection, TextSelection, type Transaction } from "@tiptap/pm/state";
import { liftListItem, sinkListItem } from "@tiptap/pm/schema-list";
import { yUndoPluginKey } from "y-prosemirror";
import type { Doc, UndoManager } from "yjs";
import type { Awareness } from "y-protocols/awareness";
import type { ConnectionStatus } from "./collaboration.js";
import { createSingleEditorGate } from "./single-editor.js";
import { captureMoveUnits, removeMoveUnits, reorderMoveUnits, type MoveUnits } from "./block-move-units.js";

/** One note/editor lifetime. noteKey must include vault identity, not a title/path label. */
export interface BlockMoveOptions {
  readonly editor: Editor;
  readonly document: Doc;
  readonly noteKey: string;
  readonly awareness?: Awareness;
  readonly connection?: ConnectionStatus;
  /** Rechecked at invocation; the host supplies mode/body/authorization readiness. */
  readonly canInteract?: () => boolean;
}
/** Opaque capture; backing editor/document/unit are controller-private. */
export interface BlockMoveToken { readonly label: string; readonly index: number; readonly count: number; readonly start: number; readonly end: number; readonly rootStart: number; readonly inline: boolean }
/** Geometry inputs for the exact captured movement scope. */
export interface BlockMoveTarget { readonly start: number; readonly end: number; readonly inline: boolean }
/** Distinguishes document invalidation from a known readiness-state change. */
export type BlockMoveChange = "document" | "safety";
/** Keyboard mutations over the exact highlighted structural range. */
export type BlockEditAction = "delete" | "indent" | "outdent";
/** Bounded mutation API; boundaries index the exact captured, pre-delete movement units. */
export interface BlockMover {
  /** Delete or change list nesting in one isolated, readiness-checked undo step. */
  edit(token: BlockMoveToken, action: BlockEditAction): boolean;
  /**
   * Capture an individual list item/explicit line, or a complete non-list root. With
   * `display`, a capture is also made while the only refusal is this editor's own unsent
   * updates — for showing the handles, never for writing: `isCurrent` still refuses it.
   */
  capture(pos: number, display?: boolean): BlockMoveToken | undefined;
  /** Capture a contiguous range in one movement scope; the protected title is excluded. */
  captureRange(anchor: number, head: number): BlockMoveToken | undefined;
  /** Recapture the moved range after a successful drop, if its document is still current. */
  moved(token: BlockMoveToken): BlockMoveToken | undefined;
  /** Read targets only for a current token; indices match canDrop/drop boundaries. */
  targets(token: BlockMoveToken): readonly BlockMoveTarget[];
  /** Recheck lifetime, exact doc/generation and current single-editor/runtime readiness. */
  isCurrent(token: BlockMoveToken): boolean;
  /** Exact doc/generation and readiness except this editor's own unsent updates; never permits writes. */
  isVisible(token: BlockMoveToken): boolean;
  /** Exact moved snapshot waiting only for its own pending updates; never permits writes. */
  isPending(token: BlockMoveToken): boolean;
  /** Test a pre-delete boundary without writing; indices source/source+1 are no-ops. */
  canDrop(token: BlockMoveToken, boundary: number): boolean;
  /** Apply one adjacent move and isolate its real Y undo capture. */
  move(token: BlockMoveToken, direction: "up" | "down"): boolean;
  /** Apply one bounded delete/insert transaction; never accept external node/drop data. */
  drop(token: BlockMoveToken, boundary: number): boolean;
  /** Observe known-peer/connection/registration/Y-update changes; teardown is idempotent. */
  subscribe(listener: (change: BlockMoveChange) => void): () => void;
  destroy(): void;
}
interface Capture { doc: PMNode; node: PMNode; generation: number; plan?: MoveUnits }
/** Exact isolated history states avoid ambiguous matches between identical items/lines. */
interface SelectionState { readonly doc: PMNode; readonly anchor: number; readonly head: number }
interface MovedSelection { readonly before: SelectionState; readonly after: SelectionState; readonly kind: "text" | "node" }
// why: a move is a delete plus an insert, so the root becomes new Yjs items and
// y-prosemirror's relative positions resolve into a neighbour on undo/redo. The undo stack
// item carries the logical position instead, keyed privately on its metadata map.
const MOVED_SELECTION = Symbol("memberberry-moved-selection");
function title(doc: PMNode): PMNode | undefined {
  return doc.firstChild?.type.name === "heading" && doc.firstChild.attrs["level"] === 1 ? doc.firstChild : undefined;
}
function label(node: PMNode): string {
  if (node.type.name === "bullet_list" || node.type.name === "ordered_list") {
    let tasks = true;
    node.forEach(child => { if (child.type.name !== "task_item") tasks = false; });
    return tasks ? "Move task list" : node.type.name === "ordered_list" ? "Move numbered list" : "Move list";
  }
  if (node.type.name === "paragraph" && node.childCount === 1 && node.firstChild?.type.name === "image") return "Move image";
  return `Move ${node.type.name.replaceAll("_", " ").replace("blockquote", "quote")}`;
}
function offset(doc: PMNode, index: number): number {
  let pos = 0;
  for (let i = 0; i < index; i++) pos += doc.child(i).nodeSize;
  return pos;
}
/** Creates a local controller. Known peers are refused; this is not a distributed lock. */
export function createBlockMover(options: BlockMoveOptions): BlockMover {
  const { editor } = options;
  const captures = new WeakMap<BlockMoveToken, Capture>();
  const movedRanges = new WeakMap<BlockMoveToken, { doc: PMNode; generation: number; anchor: number; head: number }>();
  let destroyed = false;
  let generation = 0;
  const listeners = new Set<(change: BlockMoveChange) => void>();
  const changed = (change: BlockMoveChange): void => { if (!destroyed) for (const listener of listeners) listener(change); };
  const gate = createSingleEditorGate(options);
  const usable = (): boolean =>
    !destroyed && !editor.isDestroyed && editor.isEditable && editor.view.editable && !editor.view.composing
    && (options.canInteract?.() ?? true);
  const allowed = (): boolean => usable() && gate.refusal() === undefined;
  // why: every keystroke is briefly an unsent update; hiding the handles for it made them
  // flicker while typing. Writes still pass through `allowed` at invocation (SPEC §8.4).
  const displayable = (): boolean => { if (!usable()) return false; const refusal = gate.refusal(); return refusal === undefined || refusal === "pending"; };
  const capture = (pos: number, display = false): BlockMoveToken | undefined => {
    if (!(display ? displayable() : allowed())) return undefined;
    const doc = editor.state.doc;
    if (!Number.isInteger(pos) || pos < 0 || pos > doc.content.size) return undefined;
    const resolved = doc.resolve(pos);
    const index = resolved.index(0);
    if (index >= doc.childCount || (index === 0 && title(doc))) return undefined;
    const expanded = captureMoveUnits(doc, pos);
    const unit = expanded?.plan.units[expanded.index];
    const node = unit?.node ?? doc.child(index);
    // why: selection already resolves the root start; do not scan preceding roots on typing.
    const rootStart = resolved.depth === 0 ? pos : resolved.before(1);
    const start = unit?.start ?? rootStart;
    const token = Object.freeze({ label: unit?.inline ? "Move text line" : label(node), index: expanded?.index ?? index, count: 1, start, end: unit?.end ?? start + node.nodeSize, rootStart, inline: unit?.inline ?? false });
    captures.set(token, { doc, node, generation, ...(expanded ? { plan: expanded.plan } : {}) });
    return token;
  };
  const captureRange = (anchor: number, head: number, pending = false): BlockMoveToken | undefined => {
    if (!allowed() && !(pending && usable() && gate.refusal() === "pending")) return undefined;
    const doc = editor.state.doc;
    if (![anchor, head].every(pos => Number.isInteger(pos) && pos >= 0 && pos < doc.content.size)) return undefined;
    const first = captureMoveUnits(doc, anchor, true);
    const last = captureMoveUnits(doc, head, true);
    if (!first || !last || first.plan.parent !== last.plan.parent || first.plan.from !== last.plan.from) return undefined;
    const index = Math.min(first.index, last.index);
    const count = Math.abs(first.index - last.index) + 1;
    const unit = first.plan.units[index]; const end = first.plan.units[index + count - 1];
    if (!unit || !end || (first.plan.parent === doc && title(doc) && index === 0)) return undefined;
    const token = Object.freeze({ label: count > 1 ? `Move ${count} blocks` : unit.inline ? "Move text line" : label(unit.node), index, count, start: unit.start, end: end.end, rootStart: unit.rootStart, inline: unit.inline });
    captures.set(token, { doc, node: unit.node, generation, plan: first.plan });
    return token;
  };
  const isCurrent = (token: BlockMoveToken): boolean => {
    const saved = captures.get(token);
    return allowed() && saved !== undefined && saved.doc === editor.state.doc && saved.generation === generation;
  };
  const isVisible = (token: BlockMoveToken): boolean => {
    const saved = captures.get(token);
    return displayable() && saved !== undefined && saved.doc === editor.state.doc && saved.generation === generation;
  };
  const isPending = (token: BlockMoveToken): boolean => {
    const saved = captures.get(token);
    return usable() && gate.refusal() === "pending" && saved !== undefined && saved.doc === editor.state.doc && saved.generation === generation;
  };
  const canDrop = (token: BlockMoveToken, boundary: number): boolean => {
    if (!isCurrent(token)) return false;
    const saved = captures.get(token);
    const first = saved?.plan && saved.plan.parent.type.name !== "doc" ? 0 : title(editor.state.doc) ? 1 : 0;
    if (!saved || !Number.isInteger(boundary) || boundary < first || boundary > (saved.plan?.units.length ?? saved.doc.childCount) || (boundary >= token.index && boundary <= token.index + token.count)) return false;
    if (!saved.plan && !title(saved.doc) && token.index === 0 && saved.doc.childCount > 1) {
      const next = saved.doc.child(1);
      if (next.type.name === "heading" && next.attrs["level"] === 1) return false;
    }
    return !(boundary === 0 && saved.node.type.name === "heading" && saved.node.attrs["level"] === 1);
  };
  const drop = (token: BlockMoveToken, boundary: number): boolean => {
    if (!canDrop(token, boundary)) return false;
    const saved = captures.get(token);
    if (!saved) return false;
    const selection = editor.state.selection;
    const tr = editor.state.tr;
    let insertion = token.start;
    let relocate: (pos: number) => number;
    if (saved.plan) {
      const result = reorderMoveUnits(tr, saved.plan, token.index, boundary, token.count);
      if (!result) return false;
      relocate = result.relocate;
      insertion = relocate(token.start);
    } else {
      tr.delete(token.start, token.end);
      insertion = tr.mapping.map(offset(saved.doc, boundary), -1);
      tr.insert(insertion, saved.node);
      const inside = (pos: number) => pos > token.start && pos < token.end;
      relocate = pos => inside(pos) ? insertion + pos - token.start : tr.mapping.map(pos);
    }
    const originalTitle = title(saved.doc);
    if (originalTitle ? !tr.doc.firstChild?.eq(originalTitle) : title(tr.doc) !== undefined) return false;
    if (tr.doc.eq(saved.doc)) return false;
    if (selection instanceof TextSelection) tr.setSelection(TextSelection.create(tr.doc, relocate(selection.anchor), relocate(selection.head)));
    else if (selection instanceof NodeSelection && saved.plan) tr.setSelection(NodeSelection.create(tr.doc, relocate(selection.from)));
    else if (selection instanceof NodeSelection && selection.from === token.start) tr.setSelection(NodeSelection.create(tr.doc, insertion));
    // A nested atom (an image inside the moved paragraph) keeps its own node selection.
    else if (selection instanceof NodeSelection && selection.from > token.start && selection.from < token.end) tr.setSelection(NodeSelection.create(tr.doc, relocate(selection.from)));
    tr.setStoredMarks(editor.state.storedMarks);
    const manager = (yUndoPluginKey.getState(editor.state) as { undoManager: UndoManager } | undefined)?.undoManager;
    manager?.stopCapturing();
    try { editor.view.dispatch(tr); } finally { manager?.stopCapturing(); }
    const applied = editor.state.doc.eq(tr.doc);
    if (applied && saved.plan) {
      const first = saved.plan.units[token.index]; const last = saved.plan.units[token.index + token.count - 1];
      if (first && last) movedRanges.set(token, { doc: tr.doc, generation, anchor: relocate(first.start), head: relocate(last.start) });
    }
    if (applied && (selection instanceof TextSelection || selection instanceof NodeSelection)) {
      manager?.undoStack[manager.undoStack.length - 1]?.meta.set(MOVED_SELECTION, {
        before: { doc: saved.doc, anchor: selection.anchor, head: selection.head },
        after: { doc: tr.doc, anchor: tr.selection.anchor, head: tr.selection.head },
        kind: selection instanceof NodeSelection ? "node" : "text",
      } satisfies MovedSelection);
    }
    return applied;
  };
  const history = (yUndoPluginKey.getState(editor.state) as { undoManager: UndoManager } | undefined)?.undoManager;
  const edit = (token: BlockMoveToken, action: BlockEditAction): boolean => {
    if (!isCurrent(token)) return false;
    const saved = captures.get(token);
    if (!saved) return false;
    const plan = saved.plan ?? captureMoveUnits(saved.doc, token.start, true)?.plan;
    const index = plan?.units.findIndex(unit => unit.start === token.start) ?? -1;
    const first = plan?.units[index]; const last = plan?.units[index + token.count - 1];
    if (!plan || !first || !last || index < 0) return false;
    let transaction: Transaction | undefined;
    let nextRange: { anchor: number; head: number } | undefined;
    if (action === "delete") {
      transaction = editor.state.tr;
      if (!removeMoveUnits(transaction, plan, index, token.count)) return false;
      transaction.setSelection(Selection.near(transaction.doc.resolve(Math.min(token.start, transaction.doc.content.size))));
    } else {
      const rows = plan.units.slice(index, index + token.count);
      if (!first.parent || first.inline || !["bullet_list", "ordered_list"].includes(first.parent.type.name)
        || rows.some(row => row.parent !== first.parent || row.node.type !== first.node.type)) return false;
      // why: lifting a root task into prose would discard its checkbox/status/date attributes.
      if (action === "outdent" && first.node.type.name === "task_item" && saved.doc.resolve(first.start).depth === 1) return false;
      const from = Selection.findFrom(saved.doc.resolve(first.start + 1), 1, true)?.from;
      const to = Selection.findFrom(saved.doc.resolve(last.end - 1), -1, true)?.to;
      const lastText = Selection.findFrom(saved.doc.resolve(last.start + 1), 1, true)?.from;
      if (from === undefined || to === undefined || lastText === undefined || from >= first.end || to <= last.start || lastText >= last.end || from > to) return false;
      // why: run the standard list command against the full capture without first changing
      // the live caret or invoking collaboration plugins on a speculative selection.
      const state = EditorState.create({ doc: saved.doc, selection: TextSelection.create(saved.doc, from, to) });
      const command = action === "indent" ? sinkListItem(first.node.type) : liftListItem(first.node.type);
      if (!command(state, result => { transaction = result; }) || !transaction) return false;
      // why: the command includes each item's subtree, but recapturing at its last
      // descendant would switch selection scopes and lose the highlighted sibling group.
      nextRange = { anchor: transaction.mapping.map(from, 1), head: transaction.mapping.map(lastText, 1) };
      transaction.setSelection(Selection.near(transaction.doc.resolve(nextRange.anchor)));
    }
    const originalTitle = title(saved.doc);
    if (originalTitle ? !transaction.doc.firstChild?.eq(originalTitle) : title(transaction.doc) !== undefined) return false;
    if (transaction.doc.eq(saved.doc) || !isCurrent(token)) return false;
    transaction.setStoredMarks([]);
    const selection = editor.state.selection;
    history?.stopCapturing();
    try { editor.view.dispatch(transaction); } finally { history?.stopCapturing(); }
    if (!editor.state.doc.eq(transaction.doc)) return false;
    if (nextRange) movedRanges.set(token, { doc: transaction.doc, generation, ...nextRange });
    history?.undoStack[history.undoStack.length - 1]?.meta.set(MOVED_SELECTION, {
      before: { doc: saved.doc, anchor: selection.anchor, head: selection.head },
      after: { doc: transaction.doc, anchor: transaction.selection.anchor, head: transaction.selection.head }, kind: "text",
    } satisfies MovedSelection);
    return true;
  };
  /** Puts the selection back inside the moved root once undo or redo has restored it. */
  const restoreMovedSelection = ({ stackItem, type }: { stackItem: { meta: Map<unknown, unknown> }; type: "undo" | "redo" }): void => {
    const moved = stackItem.meta.get(MOVED_SELECTION) as MovedSelection | undefined;
    if (moved === undefined || destroyed || editor.isDestroyed || history === undefined) return;
    // why: undoing creates the redo item (and vice versa); it must remember the same block.
    const counterpart = type === "undo" ? history.redoStack[history.redoStack.length - 1] : history.undoStack[history.undoStack.length - 1];
    counterpart?.meta.set(MOVED_SELECTION, moved);
    const target = type === "undo" ? moved.before : moved.after;
    const doc = editor.state.doc;
    if (!doc.eq(target.doc)) return;
    try {
      const selection = moved.kind === "node"
        ? NodeSelection.create(doc, target.anchor)
        : TextSelection.create(doc, target.anchor, target.head);
      editor.view.dispatch(editor.state.tr.setSelection(selection));
    } catch {
      // why: the restored root no longer has that position; keep y-prosemirror's selection.
    }
  };
  history?.on("stack-item-popped", restoreMovedSelection);
  const move = (token: BlockMoveToken, direction: "up" | "down"): boolean => drop(token, direction === "up" ? token.index - 1 : token.index + token.count + 1);
  const moved = (token: BlockMoveToken): BlockMoveToken | undefined => {
    const range = movedRanges.get(token);
    return range?.doc === editor.state.doc && range.generation === generation ? captureRange(range.anchor, range.head, true) : undefined;
  };
  const destroy = (): void => {
    if (destroyed) return;
    destroyed = true;
    history?.off("stack-item-popped", restoreMovedSelection);
    editor.off("destroy", destroy);
    options.document.off("update", updated);
    options.document.off("destroy", destroy);
    unsubscribeSafety();
    listeners.clear();
    gate.destroy();
  };
  const updated = (): void => { generation++; changed("document"); };
  const unsubscribeSafety = gate.subscribe(() => { changed("safety"); });
  options.document.on("update", updated);
  options.document.on("destroy", destroy);
  editor.on("destroy", destroy);
  const subscribe = (listener: (change: BlockMoveChange) => void): (() => void) => {
    if (!destroyed) listeners.add(listener);
    return () => { listeners.delete(listener); };
  };
  const targets = (token: BlockMoveToken): readonly BlockMoveTarget[] => {
    if (!isCurrent(token)) return [];
    const saved = captures.get(token); if (!saved) return [];
    if (saved.plan) return saved.plan.units;
    const units: BlockMoveTarget[] = [];
    saved.doc.forEach((node, start) => units.push({ start, end: start + node.nodeSize, inline: false }));
    return units;
  };
  return { capture, captureRange, moved, move, drop, edit, isCurrent, isVisible, isPending, canDrop, targets, subscribe, destroy };
}
