/**
 * Lightweight, zero-dependency syntax highlighting for fenced code blocks.
 *
 * Highlights run strictly as ProseMirror inline decorations so the document and CRDT
 * remain untouched plain text, and every colour comes from the design-token contract.
 */

import type { Node as PMNode } from "@tiptap/pm/model";
import { Plugin, PluginKey } from "@tiptap/pm/state";
import { Decoration, DecorationSet } from "@tiptap/pm/view";

import { loadedCodeInfoCodec, type CodeInfoCodec } from "../notes.js";

/** Token kinds mapped to `.mb-tok-*` CSS classes in `code-block.css`. */
export type HighlightKind = "comment" | "string" | "keyword" | "number" | "type" | "property";

export interface HighlightSpan {
  readonly from: number;
  readonly to: number;
  readonly kind: HighlightKind;
}

/** Skip highlighting very large code blocks to protect the keystroke budget (§21). */
export const MAX_HIGHLIGHT_CHARS = 20_000;

type Family = "js" | "python" | "rust" | "c" | "go" | "json" | "shell" | "sql" | "markup" | "css" | "yaml";

const FAMILY_BY_LANG: Readonly<Record<string, Family>> = {
  js: "js", javascript: "js", jsx: "js", mjs: "js", cjs: "js",
  ts: "js", typescript: "js", tsx: "js",
  py: "python", python: "python",
  rs: "rust", rust: "rust",
  c: "c", h: "c", cpp: "c", "c++": "c", cxx: "c", cc: "c", cs: "c", csharp: "c", java: "c", kotlin: "c", swift: "c",
  go: "go", golang: "go",
  json: "json", jsonc: "json",
  sh: "shell", bash: "shell", zsh: "shell", shell: "shell",
  sql: "sql",
  html: "markup", xml: "markup", svg: "markup",
  css: "css", scss: "css",
  yaml: "yaml", yml: "yaml", toml: "yaml",
};

const KEYWORDS: Readonly<Record<Family, ReadonlySet<string>>> = {
  js: new Set([
    "async", "await", "break", "case", "catch", "class", "const", "continue", "debugger", "default",
    "delete", "do", "else", "enum", "export", "extends", "false", "finally", "for", "from",
    "function", "if", "implements", "import", "in", "instanceof", "interface", "let", "new", "null",
    "of", "private", "protected", "public", "readonly", "return", "static", "super", "switch", "this",
    "throw", "true", "try", "type", "typeof", "undefined", "var", "void", "while", "with", "yield",
  ]),
  python: new Set([
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif",
    "else", "except", "False", "finally", "for", "from", "global", "if", "import", "in", "is",
    "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True", "try", "while",
    "with", "yield",
  ]),
  rust: new Set([
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe",
    "use", "where", "while",
  ]),
  c: new Set([
    "auto", "bool", "break", "case", "catch", "char", "class", "const", "continue", "default", "do",
    "double", "else", "enum", "explicit", "export", "extern", "false", "final", "float", "for",
    "goto", "if", "implements", "import", "inline", "int", "interface", "long", "namespace", "new",
    "null", "nullptr", "operator", "override", "package", "private", "protected", "public", "return",
    "short", "signed", "sizeof", "static", "struct", "switch", "template", "this", "throw", "true",
    "try", "typedef", "typename", "union", "unsigned", "using", "virtual", "void", "volatile", "while",
  ]),
  go: new Set([
    "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "false",
    "for", "func", "go", "goto", "if", "import", "interface", "iota", "map", "nil", "package",
    "range", "return", "select", "struct", "switch", "true", "type", "var",
  ]),
  json: new Set(["true", "false", "null"]),
  shell: new Set([
    "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if", "in",
    "local", "readonly", "return", "select", "then", "until", "while", "true", "false",
  ]),
  sql: new Set([
    "select", "from", "where", "insert", "into", "values", "update", "set", "delete", "create",
    "table", "index", "alter", "drop", "join", "left", "right", "inner", "outer", "on", "as",
    "and", "or", "not", "in", "is", "null", "order", "by", "group", "having", "limit", "offset",
    "distinct", "union", "all", "case", "when", "then", "else", "end", "true", "false", "with",
  ]),
  markup: new Set([]),
  css: new Set(["important", "from", "to", "and", "not", "only"]),
  yaml: new Set(["true", "false", "null", "yes", "no"]),
};

const FAMILY_RULES: Readonly<Record<Family, RegExp>> = {
  js: /(?<comment>\/\/[^\n]*|\/\*[\s\S]*?\*\/)|(?<string>`(?:\\[\s\S]|[^`\\])*`|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*')|(?<number>\b(?:0x[0-9a-fA-F_]+|0b[01_]+|\d[\d_]*(?:\.\d[\d_]*)?(?:[eE][+-]?\d+)?)\b)|(?<word>\b[A-Za-z_$][\w$]*\b)/gu,
  python: /(?<comment>#[^\n]*)|(?<string>"""[\s\S]*?"""|'''[\s\S]*?'''|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*')|(?<number>\b(?:0x[0-9a-fA-F_]+|0b[01_]+|\d[\d_]*(?:\.\d[\d_]*)?(?:[eE][+-]?\d+)?)\b)|(?<word>\b[A-Za-z_]\w*\b)/gu,
  rust: /(?<comment>\/\/[^\n]*|\/\*[\s\S]*?\*\/)|(?<string>"(?:\\[\s\S]|[^"\\])*"|'(?:\\.|[^'\\\n])')|(?<number>\b(?:0x[0-9a-fA-F_]+|0b[01_]+|\d[\d_]*(?:\.\d[\d_]*)?(?:[eE][+-]?\d+)?)\b)|(?<word>\b[A-Za-z_]\w*\b)/gu,
  c: /(?<comment>\/\/[^\n]*|\/\*[\s\S]*?\*\/)|(?<string>"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*')|(?<number>\b(?:0x[0-9a-fA-F]+|\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)\b)|(?<word>\b[A-Za-z_]\w*\b)/gu,
  go: /(?<comment>\/\/[^\n]*|\/\*[\s\S]*?\*\/)|(?<string>`[^`]*`|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*')|(?<number>\b(?:0x[0-9a-fA-F_]+|\d[\d_]*(?:\.\d[\d_]*)?(?:[eE][+-]?\d+)?)\b)|(?<word>\b[A-Za-z_]\w*\b)/gu,
  json: /(?<comment>\/\/[^\n]*|\/\*[\s\S]*?\*\/)|(?<property>"(?:\\.|[^"\\\n])*"(?=\s*:))|(?<string>"(?:\\.|[^"\\\n])*")|(?<number>-?\b\d+(?:\.\d+)?(?:[eE][+-]?\d+)?\b)|(?<word>\b(?:true|false|null)\b)/gu,
  shell: /(?<comment>#[^\n]*)|(?<string>"(?:\\.|[^"\\])*"|'[^']*')|(?<property>\$\{?[A-Za-z_]\w*\}?)|(?<number>\b\d+\b)|(?<word>\b[A-Za-z_]\w*\b)/gu,
  sql: /(?<comment>--[^\n]*|\/\*[\s\S]*?\*\/)|(?<string>'(?:''|[^'])*')|(?<number>\b\d+(?:\.\d+)?\b)|(?<word>\b[A-Za-z_]\w*\b)/gu,
  markup: /(?<comment><!--[\s\S]*?-->)|(?<string>"[^"]*"|'[^']*')|(?<keyword><\/?[A-Za-z][\w:-]*|\/>|>)|(?<property>\b[A-Za-z_:][\w:.-]*(?=\s*=))/gu,
  css: /(?<comment>\/\*[\s\S]*?\*\/)|(?<string>"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*')|(?<keyword>@[A-Za-z-]+)|(?<property>--[A-Za-z0-9_-]+|\b[a-z-]+(?=\s*:))|(?<number>\b\d+(?:\.\d+)?(?:px|rem|em|vh|vw|%|s|ms|deg)?\b)/gu,
  yaml: /(?<comment>#[^\n]*)|(?<string>"(?:\\.|[^"\\\n])*"|'[^'\n]*')|(?<property>^[ \t]*[A-Za-z0-9_.-]+(?=\s*[:=]))|(?<number>\b\d+(?:\.\d+)?\b)|(?<word>\b(?:true|false|null|yes|no)\b)/gmu,
};

/** Tokenizes `code` for `language` into sorted, non-overlapping highlight spans. */
export function highlightCode(code: string, language: string): readonly HighlightSpan[] {
  if (code.length === 0 || code.length > MAX_HIGHLIGHT_CHARS) return [];
  const family = FAMILY_BY_LANG[language.trim().toLowerCase()];
  if (family === undefined) return [];
  const template = FAMILY_RULES[family];
  const regex = new RegExp(template.source, template.flags);
  const keywords = KEYWORDS[family];
  const spans: HighlightSpan[] = [];

  for (const match of code.matchAll(regex)) {
    const groups = match.groups;
    const from = match.index;
    const text = match[0];
    if (groups === undefined || from === undefined || text.length === 0) continue;
    const to = from + text.length;
    if (groups["comment"] !== undefined) {
      spans.push({ from, to, kind: "comment" });
    } else if (groups["property"] !== undefined) {
      spans.push({ from, to, kind: "property" });
    } else if (groups["string"] !== undefined) {
      spans.push({ from, to, kind: "string" });
    } else if (groups["number"] !== undefined) {
      spans.push({ from, to, kind: "number" });
    } else if (groups["keyword"] !== undefined) {
      spans.push({ from, to, kind: "keyword" });
    } else if (groups["word"] !== undefined) {
      const lookup = family === "sql" ? text.toLowerCase() : text;
      if (keywords.has(lookup)) {
        spans.push({ from, to, kind: "keyword" });
      } else if (family !== "shell" && family !== "sql" && family !== "json" && family !== "yaml" && /^[A-Z][A-Za-z0-9_]*$/.test(text)) {
        spans.push({ from, to, kind: "type" });
      }
    }
  }
  return spans;
}

const highlightKey = new PluginKey<DecorationSet>("memberberryCodeHighlight");

/** ProseMirror plugin that decorates `code_block` nodes with cached syntax-highlight spans. */
export function codeHighlightPlugin(codec: CodeInfoCodec = loadedCodeInfoCodec()): Plugin<DecorationSet> {
  // why: ProseMirror keeps unchanged code_block nodes reference-identical across edits, so
  // caching by node makes typing elsewhere in a large note O(1) per untouched code block.
  const cache = new WeakMap<PMNode, readonly HighlightSpan[]>();

  const build = (doc: PMNode): DecorationSet => {
    const decorations: Decoration[] = [];
    doc.descendants((node, pos) => {
      if (node.type.name !== "code_block") return true;
      const rawLang = typeof node.attrs["lang"] === "string" ? node.attrs["lang"] : null;
      const language = codec.parse(rawLang).language;
      if (language === "" || language.toLowerCase() === "mermaid") return false;
      let spans = cache.get(node);
      if (spans === undefined) {
        spans = highlightCode(node.textContent, language);
        cache.set(node, spans);
      }
      const base = pos + 1;
      for (const span of spans) {
        decorations.push(Decoration.inline(base + span.from, base + span.to, { class: `mb-tok-${span.kind}` }));
      }
      return false;
    });
    return decorations.length === 0 ? DecorationSet.empty : DecorationSet.create(doc, decorations);
  };

  return new Plugin<DecorationSet>({
    key: highlightKey,
    state: {
      init: (_config, state) => build(state.doc),
      apply: (tr, previous, _oldState, newState) => (tr.docChanged ? build(newState.doc) : previous),
    },
    props: {
      decorations(state) {
        return highlightKey.getState(state) ?? DecorationSet.empty;
      },
    },
  });
}
