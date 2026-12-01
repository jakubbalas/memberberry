/**
 * Notion-styled code block NodeView with language selector, copy, wrap toggle and caption.
 *
 * All metadata lives in the existing CommonMark info string (`lang` attribute) via the shared
 * Rust WASM codec (`mb_core::code_info`), keeping note storage plain Markdown (C2).
 */

import type { Node as PMNode } from "@tiptap/pm/model";
import type { EditorView, NodeView } from "@tiptap/pm/view";

import { loadedCodeInfoCodec, type CodeInfo, type CodeInfoCodec } from "../notes.js";
import "./code-block.css";

/** Curated languages offered in the code block picker. Unknown languages still round-trip. */
export const CODE_LANGUAGES: readonly { readonly id: string; readonly label: string }[] = [
  { id: "", label: "Plain text" },
  { id: "javascript", label: "JavaScript" },
  { id: "typescript", label: "TypeScript" },
  { id: "python", label: "Python" },
  { id: "rust", label: "Rust" },
  { id: "go", label: "Go" },
  { id: "bash", label: "Bash" },
  { id: "json", label: "JSON" },
  { id: "html", label: "HTML" },
  { id: "css", label: "CSS" },
  { id: "sql", label: "SQL" },
  { id: "yaml", label: "YAML" },
  { id: "toml", label: "TOML" },
  { id: "markdown", label: "Markdown" },
  { id: "c", label: "C" },
  { id: "cpp", label: "C++" },
  { id: "csharp", label: "C#" },
  { id: "java", label: "Java" },
  { id: "diff", label: "Diff" },
  { id: "mermaid", label: "Mermaid" },
];

const LANGUAGE_ALIASES: Readonly<Record<string, string>> = {
  js: "javascript",
  jsx: "javascript",
  mjs: "javascript",
  cjs: "javascript",
  ts: "typescript",
  tsx: "typescript",
  py: "python",
  rs: "rust",
  sh: "bash",
  zsh: "bash",
  shell: "bash",
  md: "markdown",
  yml: "yaml",
  "c++": "cpp",
  cc: "cpp",
  cxx: "cpp",
  cs: "csharp",
  golang: "go",
};

/** How long the "Copied" confirmation stays visible on the Copy button. */
export const COPY_FEEDBACK_MS = 1800;

const SVG_NS = "http://www.w3.org/2000/svg";

/** Resolves a language token (including common aliases) to its display label. */
export function languageLabel(language: string): string {
  const trimmed = language.trim();
  if (trimmed === "") return "Plain text";
  const lower = trimmed.toLowerCase();
  const canonical = LANGUAGE_ALIASES[lower] ?? lower;
  const known = CODE_LANGUAGES.find((entry) => entry.id === canonical);
  return known?.label ?? trimmed;
}

export interface CodeBlockViewOptions {
  readonly codec?: CodeInfoCodec;
  readonly isMermaid?: (node: PMNode) => boolean;
  readonly copyText?: (text: string) => Promise<void>;
}

/** NodeView for non-Mermaid fenced code blocks. */
export class CodeBlockView implements NodeView {
  readonly dom: HTMLElement;
  readonly contentDOM: HTMLElement;
  private readonly toolbar: HTMLElement;
  private readonly langSelect: HTMLSelectElement;
  private readonly copyButton: HTMLButtonElement;
  private readonly wrapButton: HTMLButtonElement;
  private readonly captionButton: HTMLButtonElement;
  private readonly captionWrap: HTMLElement;
  private readonly captionText: HTMLElement;
  private readonly captionInput: HTMLInputElement;
  private readonly status: HTMLElement;
  private readonly codec: CodeInfoCodec;
  private readonly isMermaid: (node: PMNode) => boolean;
  private readonly copyText: (text: string) => Promise<void>;
  private node: PMNode;
  private customOption: HTMLOptionElement | undefined;
  private editingCaption = false;
  private cancelCaptionBlur = false;
  private wrapped = false;
  private copyTimer: ReturnType<typeof setTimeout> | undefined;
  private destroyed = false;

  constructor(
    node: PMNode,
    private readonly view: EditorView,
    private readonly getPos: () => number | undefined,
    options: CodeBlockViewOptions = {},
  ) {
    this.node = node;
    this.codec = options.codec ?? loadedCodeInfoCodec();
    this.isMermaid = options.isMermaid ?? ((candidate) => this.parseInfo(candidate).language.toLowerCase() === "mermaid");
    this.copyText = options.copyText ?? defaultCopyText;

    const doc = view.dom.ownerDocument;
    this.dom = doc.createElement("div");
    this.dom.className = "mb-code-block";

    const surface = doc.createElement("div");
    surface.className = "mb-code-surface";

    this.toolbar = doc.createElement("div");
    this.toolbar.className = "mb-code-toolbar";
    this.toolbar.contentEditable = "false";
    this.toolbar.setAttribute("role", "toolbar");
    this.toolbar.setAttribute("aria-label", "Code block actions");

    const langWrap = doc.createElement("label");
    langWrap.className = "mb-code-lang-wrap";
    const langSr = doc.createElement("span");
    langSr.className = "mb-sr-only";
    langSr.textContent = "Code language";
    this.langSelect = doc.createElement("select");
    this.langSelect.className = "mb-code-lang";
    this.langSelect.setAttribute("aria-label", "Code language");
    for (const entry of CODE_LANGUAGES) {
      const option = doc.createElement("option");
      option.value = entry.id;
      option.textContent = entry.label;
      this.langSelect.append(option);
    }
    this.langSelect.addEventListener("change", () => {
      this.commitInfo({ ...this.parseInfo(this.node), language: this.langSelect.value });
    });
    langWrap.append(langSr, this.langSelect);

    const separator = doc.createElement("span");
    separator.className = "mb-code-sep";
    separator.setAttribute("aria-hidden", "true");

    this.copyButton = doc.createElement("button");
    this.copyButton.type = "button";
    this.copyButton.className = "mb-code-action mb-code-copy";
    this.copyButton.setAttribute("aria-label", "Copy code");
    this.copyButton.title = "Copy code";
    this.copyButton.append(copyIcon(doc));
    this.copyButton.addEventListener("mousedown", (event) => { event.preventDefault(); });
    this.copyButton.addEventListener("click", (event) => {
      event.preventDefault();
      void this.onCopy();
    });

    this.wrapButton = doc.createElement("button");
    this.wrapButton.type = "button";
    this.wrapButton.className = "mb-code-action mb-code-wrap";
    this.wrapButton.setAttribute("aria-label", "Wrap lines");
    this.wrapButton.setAttribute("aria-pressed", "false");
    this.wrapButton.title = "Wrap lines";
    this.wrapButton.append(wrapIcon(doc));
    this.wrapButton.addEventListener("mousedown", (event) => { event.preventDefault(); });
    this.wrapButton.addEventListener("click", (event) => {
      event.preventDefault();
      this.wrapped = !this.wrapped;
      this.dom.classList.toggle("mb-code-wrapped", this.wrapped);
      this.wrapButton.setAttribute("aria-pressed", String(this.wrapped));
    });

    this.captionButton = doc.createElement("button");
    this.captionButton.type = "button";
    this.captionButton.className = "mb-code-action mb-code-caption-btn";
    this.captionButton.setAttribute("aria-label", "Caption");
    this.captionButton.setAttribute("aria-pressed", "false");
    this.captionButton.title = "Caption";
    this.captionButton.append(captionIcon(doc));
    this.captionButton.addEventListener("mousedown", (event) => { event.preventDefault(); });
    this.captionButton.addEventListener("click", (event) => {
      event.preventDefault();
      this.openCaptionEditor();
    });

    this.toolbar.append(langWrap, separator, this.copyButton, this.wrapButton, this.captionButton);

    const pre = doc.createElement("pre");
    pre.className = "mb-code-pre";
    this.contentDOM = doc.createElement("code");
    this.contentDOM.className = "mb-code-content";
    pre.append(this.contentDOM);
    surface.append(this.toolbar, pre);

    this.captionWrap = doc.createElement("div");
    this.captionWrap.className = "mb-code-caption-wrap";
    this.captionWrap.contentEditable = "false";
    this.captionWrap.hidden = true;

    this.captionText = doc.createElement("p");
    this.captionText.className = "mb-code-caption-text";
    this.captionText.addEventListener("click", (event) => {
      if (!this.view.editable) return;
      event.preventDefault();
      this.openCaptionEditor();
    });
    this.captionText.addEventListener("keydown", (event) => {
      if (!this.view.editable) return;
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        this.openCaptionEditor();
      }
    });

    this.captionInput = doc.createElement("input");
    this.captionInput.type = "text";
    this.captionInput.className = "mb-code-caption-input";
    this.captionInput.placeholder = "Write a caption…";
    this.captionInput.setAttribute("aria-label", "Code block caption");
    this.captionInput.hidden = true;
    this.captionInput.addEventListener("keydown", (event) => {
      if (event.key === "Enter") {
        event.preventDefault();
        event.stopPropagation();
        this.commitCaption(true);
      } else if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        this.cancelCaption();
      }
    });
    this.captionInput.addEventListener("blur", () => {
      if (this.cancelCaptionBlur) {
        this.cancelCaptionBlur = false;
        return;
      }
      if (this.editingCaption) this.commitCaption(false);
    });

    this.captionWrap.append(this.captionText, this.captionInput);

    this.status = doc.createElement("span");
    this.status.className = "mb-sr-only mb-code-status";
    this.status.setAttribute("role", "status");
    this.status.setAttribute("aria-live", "polite");

    this.dom.append(surface, this.captionWrap, this.status);
    this.syncUI();
  }

  update(node: PMNode): boolean {
    if (node.type !== this.node.type || this.isMermaid(node)) return false;
    this.node = node;
    this.syncUI();
    return true;
  }

  ignoreMutation(mutation: { readonly type: string; readonly target: Node }): boolean {
    // why: toolbar, caption and status live inside this NodeView; ProseMirror owns only `contentDOM`.
    return !this.contentDOM.contains(mutation.target);
  }

  stopEvent(event: Event): boolean {
    return event.target instanceof Node
      && (this.toolbar.contains(event.target) || this.captionWrap.contains(event.target));
  }

  destroy(): void {
    this.destroyed = true;
    if (this.copyTimer !== undefined) {
      clearTimeout(this.copyTimer);
      this.copyTimer = undefined;
    }
  }

  private parseInfo(node: PMNode): CodeInfo {
    const raw = typeof node.attrs["lang"] === "string" ? node.attrs["lang"] : null;
    return this.codec.parse(raw);
  }

  private syncUI(): void {
    const info = this.parseInfo(this.node);
    const editable = this.view.editable;
    this.dom.dataset["codeLang"] = info.language;

    this.syncLanguageSelect(info.language, editable);

    const hasCaption = info.caption !== null && info.caption.length > 0;
    this.captionButton.hidden = !editable;
    this.captionButton.setAttribute("aria-pressed", String(hasCaption || this.editingCaption));
    this.captionButton.setAttribute("aria-label", hasCaption ? "Edit caption" : "Add caption");
    this.captionButton.title = hasCaption ? "Edit caption" : "Add caption";

    if (!editable && this.editingCaption) {
      this.editingCaption = false;
      this.captionInput.hidden = true;
    }

    if (this.editingCaption) {
      this.captionWrap.hidden = false;
      this.captionText.hidden = true;
      this.captionInput.hidden = false;
    } else if (hasCaption) {
      this.captionWrap.hidden = false;
      this.captionInput.hidden = true;
      this.captionText.hidden = false;
      this.captionText.textContent = info.caption;
      if (editable) {
        this.captionText.setAttribute("role", "button");
        this.captionText.tabIndex = 0;
        this.captionText.setAttribute("aria-label", "Edit caption");
      } else {
        this.captionText.removeAttribute("role");
        this.captionText.removeAttribute("tabindex");
        this.captionText.removeAttribute("aria-label");
      }
    } else {
      this.captionWrap.hidden = true;
      this.captionInput.hidden = true;
      this.captionText.hidden = true;
      this.captionText.textContent = "";
    }
  }

  private syncLanguageSelect(language: string, editable: boolean): void {
    this.langSelect.disabled = !editable;
    const trimmed = language.trim();
    const known = CODE_LANGUAGES.find((entry) => entry.id === trimmed);
    if (known !== undefined) {
      if (this.customOption !== undefined) {
        this.customOption.remove();
        this.customOption = undefined;
      }
      this.langSelect.value = known.id;
      return;
    }
    if (this.customOption === undefined) {
      this.customOption = this.view.dom.ownerDocument.createElement("option");
      this.langSelect.append(this.customOption);
    }
    this.customOption.value = trimmed;
    this.customOption.textContent = languageLabel(trimmed);
    this.langSelect.value = trimmed;
  }

  private openCaptionEditor(): void {
    if (!this.view.editable || this.destroyed) return;
    const info = this.parseInfo(this.node);
    this.editingCaption = true;
    this.captionInput.value = info.caption ?? "";
    this.syncUI();
    this.captionInput.focus();
    this.captionInput.setSelectionRange(this.captionInput.value.length, this.captionInput.value.length);
  }

  private commitCaption(restoreFocus: boolean): void {
    const nextValue = this.captionInput.value.trim();
    const info = this.parseInfo(this.node);
    this.editingCaption = false;
    const nextCaption = nextValue.length === 0 ? null : nextValue;
    if (nextCaption !== info.caption) {
      this.commitInfo({ ...info, caption: nextCaption });
    }
    this.syncUI();
    if (restoreFocus && !this.destroyed) {
      this.view.focus();
    }
  }

  private cancelCaption(): void {
    this.cancelCaptionBlur = true;
    this.editingCaption = false;
    const info = this.parseInfo(this.node);
    this.captionInput.value = info.caption ?? "";
    this.syncUI();
    if (info.caption !== null && info.caption.length > 0) this.captionText.focus();
    else this.captionButton.focus();
  }

  private commitInfo(next: CodeInfo): void {
    if (!this.view.editable || this.destroyed) return;
    const pos = this.getPos();
    if (pos === undefined) return;
    const current = this.view.state.doc.nodeAt(pos);
    if (current === null || current.type.name !== "code_block") return;
    const formatted = this.codec.format(next);
    const currentLang = typeof current.attrs["lang"] === "string" ? current.attrs["lang"] : null;
    if (formatted === currentLang) return;
    this.view.dispatch(this.view.state.tr.setNodeMarkup(pos, undefined, { ...current.attrs, lang: formatted }));
  }

  private async onCopy(): Promise<void> {
    const code = this.node.textContent;
    const doc = this.view.dom.ownerDocument;
    try {
      await this.copyText(code);
      if (this.destroyed) return;
      this.dom.dataset["copied"] = "true";
      this.copyButton.dataset["copied"] = "true";
      this.copyButton.setAttribute("aria-label", "Copied");
      this.copyButton.title = "Copied";
      this.copyButton.replaceChildren(checkIcon(doc));
      this.status.textContent = "Code copied to clipboard";
      if (this.copyTimer !== undefined) clearTimeout(this.copyTimer);
      this.copyTimer = setTimeout(() => {
        if (this.destroyed) return;
        delete this.dom.dataset["copied"];
        delete this.copyButton.dataset["copied"];
        this.copyButton.setAttribute("aria-label", "Copy code");
        this.copyButton.title = "Copy code";
        this.copyButton.replaceChildren(copyIcon(doc));
        this.copyTimer = undefined;
      }, COPY_FEEDBACK_MS);
    } catch {
      if (this.destroyed) return;
      this.status.textContent = "Could not copy code";
    }
  }
}

async function defaultCopyText(text: string): Promise<void> {
  if (typeof navigator === "undefined" || navigator.clipboard?.writeText === undefined) {
    throw new Error("clipboard unavailable");
  }
  await navigator.clipboard.writeText(text);
}

function makeSvg(doc: Document, paths: readonly string[]): SVGSVGElement {
  const svg = doc.createElementNS(SVG_NS, "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("fill", "none");
  svg.setAttribute("stroke", "currentColor");
  svg.setAttribute("stroke-width", "1.4");
  svg.setAttribute("stroke-linecap", "round");
  svg.setAttribute("stroke-linejoin", "round");
  svg.setAttribute("aria-hidden", "true");
  for (const d of paths) {
    const path = doc.createElementNS(SVG_NS, "path");
    path.setAttribute("d", d);
    svg.append(path);
  }
  return svg;
}

function copyIcon(doc: Document): SVGSVGElement {
  return makeSvg(doc, [
    "M5.5 5.5h6.75A1.25 1.25 0 0 1 13.5 6.75v6.75a1.25 1.25 0 0 1-1.25 1.25H5.5a1.25 1.25 0 0 1-1.25-1.25V6.75A1.25 1.25 0 0 1 5.5 5.5Z",
    "M3.75 10.5H3.5a1.25 1.25 0 0 1-1.25-1.25V2.5A1.25 1.25 0 0 1 3.5 1.25h6.75a1.25 1.25 0 0 1 1.25 1.25v.25",
  ]);
}

function checkIcon(doc: Document): SVGSVGElement {
  return makeSvg(doc, ["M3.25 8.5 6.5 11.75 12.75 4.75"]);
}

function wrapIcon(doc: Document): SVGSVGElement {
  return makeSvg(doc, [
    "M2.5 4h11",
    "M2.5 8h8.5a2 2 0 1 1 0 4H7.5",
    "M9.25 10.25 7.25 12l2 1.75",
    "M2.5 12h2.5",
  ]);
}

function captionIcon(doc: Document): SVGSVGElement {
  return makeSvg(doc, [
    "M2.5 3.25A1.25 1.25 0 0 1 3.75 2h8.5A1.25 1.25 0 0 1 13.5 3.25v6.5A1.25 1.25 0 0 1 12.25 11H6l-2.75 2.5V11h-.5A1.25 1.25 0 0 1 2.5 9.75v-6.5Z",
    "M5.25 5.5h5.5",
    "M5.25 8h3.5",
  ]);
}
