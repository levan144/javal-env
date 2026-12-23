import { describe, expect, it, vi } from "vitest";
import { draft, examples, setDraft, tokens, withExample } from "./rules";

describe("site rules", () => {
  it("adds examples after what is there", () => {
    const example = { label: "x", text: "gzip on;" };
    expect(withExample("", example)).toBe("gzip on;\n");
    expect(withExample("a 1;\n\n\n", example)).toBe("a 1;\n\ngzip on;\n");
  });

  it("keeps unsaved edits in the page's storage", () => {
    const stored = new Map<string, string>();
    vi.stubGlobal("localStorage", {
      getItem: (k: string) => stored.get(k) ?? null,
      setItem: (k: string, v: string) => stored.set(k, v),
    });
    expect(draft("a nginx")).toBeUndefined();
    setDraft("a nginx");
    expect(stored.size).toBe(0);
    setDraft("a nginx", { text: "new", was: "old" });
    setDraft("b nginx", { text: "b", was: "" });
    expect(draft("a nginx")).toEqual({ text: "new", was: "old" });
    setDraft("a nginx");
    expect(draft("a nginx")).toBeUndefined();
    expect(draft("b nginx")?.text).toBe("b");
    vi.unstubAllGlobals();
  });

  it("has no examples for servers it does not know", () => {
    expect(examples("apache").length).toBeGreaterThan(0);
    expect(examples("app")).toEqual([]);
  });

  it("colours without changing the text", () => {
    const text = `# note "x"\nlocation ~ \\.php$ {\n    add_header A "b # c"; gzip on;\n}\n<FilesMatch "a">\n</FilesMatch>\n\n`;
    const found = tokens(text);
    expect(found.map((t) => t.text).join("")).toBe(text);
    const of = (kind: string) => found.filter((t) => t.kind === kind).map((t) => t.text);
    expect(of("comment")).toEqual([`# note "x"`]);
    expect(of("string")).toEqual([`"b # c"`, `"a"`]);
    expect(of("name")).toEqual(["location", "add_header", "gzip", "<FilesMatch", "</FilesMatch"]);
    expect(tokens("")).toEqual([]);
  });
});
