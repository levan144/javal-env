import { describe, expect, it } from "vitest";
import { parseLimit, withOffered } from "./php";

describe("PHP settings", () => {
  it("reads limits", () => {
    expect(parseLimit(" 512 ", 16, 1024)).toBe(512);
    expect(parseLimit("0", 0, 10)).toBe(0);
    for (const bad of ["", "8", "2048", "1.5", "1G", "-20"]) expect(parseLimit(bad, 16, 1024)).toBeNull();
  });

  it("adds what the registry offers for this version", () => {
    const have = [
      { name: "curl", on: true, installed: true },
      { name: "xdebug", on: true, installed: true },
    ];
    const tools = ["nginx", "php", "php-8.4-xdebug", "php-8.4-redis", "php-8.3-apcu"].map((tool) => ({ tool, versions: ["1"] }));
    expect(withOffered(have, "8.4", tools)).toEqual([
      { name: "curl", on: true, installed: true },
      { name: "redis", on: false, installed: false },
      { name: "xdebug", on: true, installed: true },
    ]);
  });
});
