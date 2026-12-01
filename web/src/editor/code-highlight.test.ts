import { describe, expect, it } from "vitest";
import fc from "fast-check";

import { highlightCode, MAX_HIGHLIGHT_CHARS } from "./code-highlight.js";

describe("code syntax highlighting", () => {
  it("highlights JavaScript keywords, strings, comments, numbers and types", () => {
    const code = "const x = 42;\n// note\nif (x) console.log('hi'); else new Date();";
    const spans = highlightCode(code, "javascript");
    const tokens = spans.map((span) => [span.kind, code.slice(span.from, span.to)]);
    expect(tokens).toContainEqual(["keyword", "const"]);
    expect(tokens).toContainEqual(["number", "42"]);
    expect(tokens).toContainEqual(["comment", "// note"]);
    expect(tokens).toContainEqual(["keyword", "if"]);
    expect(tokens).toContainEqual(["string", "'hi'"]);
    expect(tokens).toContainEqual(["keyword", "else"]);
    expect(tokens).toContainEqual(["keyword", "new"]);
    expect(tokens).toContainEqual(["type", "Date"]);
  });

  it("highlights Rust, Python, JSON, SQL, HTML and CSS", () => {
    expect(highlightCode("fn main() { let s = \"ok\"; }", "rust").map((s) => s.kind)).toContain("keyword");
    expect(highlightCode("def run():\n  return True # ok", "py").map((s) => s.kind)).toEqual(["keyword", "keyword", "keyword", "comment"]);
    expect(highlightCode('{"key": 123, "flag": true}', "json").map((s) => s.kind)).toEqual(["property", "number", "property", "keyword"]);
    expect(highlightCode("SELECT 'a' FROM t -- c", "sql").map((s) => s.kind)).toEqual(["keyword", "string", "keyword", "comment"]);
    expect(highlightCode('<div class="a">hi</div>', "html").map((s) => s.kind)).toContain("property");
    expect(highlightCode(".a { color: 12px; }", "css").map((s) => s.kind)).toEqual(["property", "number"]);
  });

  it("returns no spans for plain text, unknown languages, or oversized blocks", () => {
    expect(highlightCode("hello else", "")).toEqual([]);
    expect(highlightCode("hello else", "unknown-lang")).toEqual([]);
    expect(highlightCode("const a = 1;\n".repeat(Math.ceil(MAX_HIGHLIGHT_CHARS / 10)), "js")).toEqual([]);
  });

  it("always produces sorted, in-bounds, non-overlapping spans for arbitrary input", () => {
    fc.assert(fc.property(
      fc.constantFrom("js", "ts", "py", "rs", "go", "c", "json", "sh", "sql", "html", "css", "yaml"),
      fc.string({ maxLength: 300 }),
      (language, code) => {
        const spans = highlightCode(code, language);
        let cursor = 0;
        for (const span of spans) {
          expect(span.from).toBeGreaterThanOrEqual(cursor);
          expect(span.to).toBeGreaterThan(span.from);
          expect(span.to).toBeLessThanOrEqual(code.length);
          cursor = span.to;
        }
      },
    ), { seed: 20261201, numRuns: 200 });
  });
});
