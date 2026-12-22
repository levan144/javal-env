import { describe, expect, it } from "vitest";
import { isSiteName, minors, nameFromFolder, parsePort, withRoute } from "./sites";

describe("site forms", () => {
  it("names a site after its project folder", () => {
    expect(nameFromFolder("C:\\www\\My Shop\\public")).toBe("my-shop");
    expect(nameFromFolder("/srv/blog/")).toBe("blog");
    expect(nameFromFolder("/srv/api_v2")).toBe("api-v2");
    expect(nameFromFolder("C:\\www")).toBe("c");
    expect(nameFromFolder("/მაღაზია")).toBe("");
    expect(isSiteName("+")).toBe(false);
    expect(isSiteName("-a")).toBe(false);
  });

  it("reads ports", () => {
    expect(parsePort(" 3000 ")).toBe(3000);
    for (const bad of ["", "0", "65536", "3.5", "x"]) expect(parsePort(bad)).toBeNull();
  });

  it("replaces the rule of the same path", () => {
    const rules = [{ path: "/socket/", port: 1 }, { path: "/api", port: 2 }];
    expect(withRoute(rules, "/socket", 3)).toEqual([{ path: "/api", port: 2 }, { path: "/socket", port: 3 }]);
  });

  it("offers one entry per PHP minor", () => {
    expect(minors(["8.3.14", "8.10.1", "8.3.2"])).toEqual(["8.10", "8.3"]);
  });
});
