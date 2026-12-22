import { describe, expect, it } from "vitest";
import { upgradesData, versionChoices } from "./versions";

describe("version choices", () => {
  it("offers nothing with one version", () => {
    expect(versionChoices(["1.30.9"], undefined, "1.30.9")).toEqual([]);
  });

  it("shows what automatic runs, and a chosen prefix", () => {
    expect(versionChoices(["1.30.9", "1.28.3"], undefined, "1.30.9").map((c) => c.label)).toEqual([
      "1.30.9 (automatic)",
      "1.30.9",
      "1.28.3",
    ]);
    expect(versionChoices(["1.28.3"], "1.28", "1.28.3").map((c) => c.value)).toEqual(["", "1.28", "1.28.3"]);
  });

  it("asks only before a database moves up a release", () => {
    expect(upgradesData("mariadb", "database", "11.4.4", "11.8.2")).toBe(true);
    expect(upgradesData("mariadb", "database", "9.7.1", "10.1.0")).toBe(true);
    expect(upgradesData("mariadb", "database", "11.4.4", "11.4.9")).toBe(false);
    expect(upgradesData("mariadb", "database", "11.8.2", "11.4.4")).toBe(false);
    expect(upgradesData("mariadb", "database", "11.4.4", "")).toBe(false);
    expect(upgradesData("postgresql", "database", "16.3", "16.6")).toBe(false);
    expect(upgradesData("nginx", "web-server", "1.28.3", "1.30.9")).toBe(false);
  });
});
