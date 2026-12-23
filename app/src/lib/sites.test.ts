import { describe, expect, it } from "vitest";
import { inFolder, isSiteName, minors, parsePort, withRoute } from "./sites";

describe("site forms", () => {
  it("knows site names", () => {
    for (const ok of ["shop", "my-shop", "a", "0"]) expect(isSiteName(ok)).toBe(true);
    // `+` opens the New site dialog.
    for (const bad of ["", "+", "-a", "a-", "Shop", "a b"]) expect(isSiteName(bad)).toBe(false);
  });

  it("reads ports", () => {
    expect(parsePort(" 3000 ")).toBe(3000);
    for (const bad of ["", "0", "65536", "3.5", "x"]) expect(parsePort(bad)).toBeNull();
  });

  it("puts a new project in a folder", () => {
    expect(inFolder("C:\\www", "shop")).toBe("C:\\www\\shop");
    expect(inFolder("C:\\ ", "shop")).toBe("C:\\shop");
    expect(inFolder("/home/ana/Sites", "shop")).toBe("/home/ana/Sites/shop");
  });

  it("replaces the rule of the same path", () => {
    const rules = [{ path: "/socket/", port: 1 }, { path: "/api", port: 2 }];
    expect(withRoute(rules, "/socket", 3)).toEqual([{ path: "/api", port: 2 }, { path: "/socket", port: 3 }]);
  });

  it("offers one entry per PHP minor", () => {
    expect(minors(["8.3.14", "8.10.1", "8.3.2"])).toEqual(["8.10", "8.3"]);
  });
});
