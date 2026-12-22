import { describe, expect, it } from "vitest";
import { examples, tokens, withExample } from "./rules";

describe("site rules", () => {
  it("adds examples after what is there", () => {
    const example = { label: "x", text: "gzip on;" };
    expect(withExample("", example)).toBe("gzip on;\n");
    expect(withExample("a 1;\n\n\n", example)).toBe("a 1;\n\ngzip on;\n");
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
