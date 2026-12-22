import { describe, expect, it } from "vitest";
import { changedSettings, filterAvailable, newRow, parseSetting, permissionLines, rawOf, sourceLabel } from "./plugins";
import type { AvailablePlugin, SettingInfo } from "./types";

const none = { ports: [], binaries: [], services: [], keeps_running: false, setup_steps: 0 };

function avail(id: string, name: string, official: boolean, category: string | null = "mail"): AvailablePlugin {
  return {
    id,
    name,
    version: "1.0.0",
    description: `${name} plugin`,
    author: null,
    license: null,
    homepage: null,
    category,
    source: official ? "official" : "third",
    source_url: "https://x/",
    official,
    permissions: none,
    installed_version: null,
    update: false,
  };
}

function setting(kind: string, extra: Partial<SettingInfo> = {}): SettingInfo {
  return {
    key: "k",
    kind,
    label: "K",
    description: "",
    default: 0,
    value: 0,
    min: null,
    max: null,
    choices: [],
    ...extra,
  };
}

describe("plugins", () => {
  it("lists what a plugin will do", () => {
    expect(permissionLines(none)).toEqual(["No services, commands or ports"]);
    expect(permissionLines({ ...none, actions: ["flush"] })).toEqual(["Offers action you run yourself: flush"]);
    expect(
      permissionLines({ ...none, code: ["health"], code_programs: ["kv-cli"], code_connects: true }),
    ).toEqual([
      "Runs its own code in a sandbox, with no files but its services' own: health",
      "Its code may run the program kv-cli",
      "Its code may connect to its own ports",
    ]);
    expect(permissionLines({ ...none, web: ["mailpit.test"] })).toEqual(["Serves a web page at mailpit.test"]);
    expect(
      permissionLines({ ports: [1025, 8025], binaries: ["mailpit"], services: ["mailpit"], keeps_running: true, setup_steps: 1 }),
    ).toEqual([
      "Listens on 127.0.0.1 ports 1025, 8025",
      "Adds command mailpit",
      "Runs service mailpit",
      "Runs 1 setup step before its first start",
      "Keeps running after Javal Env exits",
    ]);
  });

  it("filters and puts official plugins first", () => {
    const list = [avail("b.x.zz", "Zed", false), avail("a.x.mail", "Mail", true), avail("c.x.s3", "Store", true, "storage")];
    expect(filterAvailable(list, "", "").map((p) => p.name)).toEqual(["Mail", "Store", "Zed"]);
    expect(filterAvailable(list, "zed", "").map((p) => p.name)).toEqual(["Zed"]);
    expect(filterAvailable(list, "", "storage").map((p) => p.name)).toEqual(["Store"]);
    expect(filterAvailable([avail("d.x.q", "Q", true, null)], "", "other")).toHaveLength(1);
    expect(filterAvailable([avail("d.x.m", "M", true, "monitoring")], "", "other")).toHaveLength(1);
  });

  it("labels sources", () => {
    expect(sourceLabel("official")).toBe("Official");
    expect(sourceLabel("https://plugins.example.com/x/")).toBe("plugins.example.com/x");
  });

  it("checks setting values", () => {
    expect(parseSetting(setting("port"), "2525")).toEqual({ value: 2525 });
    expect(parseSetting(setting("port"), "80")).toEqual({ error: "At least 1024" });
    expect(parseSetting(setting("port"), "x")).toEqual({ error: "Enter a whole number" });
    expect(parseSetting(setting("int", { min: 1, max: 4 }), "5")).toEqual({ error: "At most 4" });
    expect(parseSetting(setting("bool"), true)).toEqual({ value: true });
    expect(parseSetting(setting("choice", { choices: ["a", "b"] }), "b")).toEqual({ value: "b" });
    expect("error" in parseSetting(setting("choice", { choices: ["a"] }), "c")).toBe(true);
    expect("error" in parseSetting(setting("string"), "{x}")).toBe(true);
    expect(parseSetting(setting("string"), "hi")).toEqual({ value: "hi" });
    expect("error" in parseSetting(setting("string"), "ა".repeat(100))).toBe(true);
    expect("error" in parseSetting(setting("string"), "a\u0085")).toBe(true);
    expect("error" in parseSetting(setting("int"), "99999999999999999999")).toBe(true);
  });

  it("sends only changed settings", () => {
    const s = [setting("port", { key: "port", value: 1025 }), setting("bool", { key: "v", value: false })];
    expect(changedSettings(s, { port: 1025, v: true })).toEqual({ v: true });
  });

  it("checks list settings row by row", () => {
    const f = (key: string, kind: string, extra: Partial<SettingInfo> = {}): SettingInfo => ({
      ...setting(kind, extra),
      key,
      label: key,
      default: kind === "bool" ? false : "",
    });
    const users = setting("list", {
      unique: "name",
      max_items: 2,
      fields: [f("admin", "bool"), f("name", "string", { required: true }), f("password", "secret")],
    });
    expect(newRow(users)).toEqual({ admin: false, name: "", password: "" });
    const rows = [{ admin: true, name: "ann", password: "x" }];
    expect(parseSetting(users, rows)).toEqual({ value: [{ admin: true, name: "ann", password: "x" }] });
    expect(parseSetting(users, [{ admin: false, name: " ", password: "" }])).toEqual({ error: "Item 1, name: Required" });
    expect(parseSetting(users, [...rows, ...rows])).toEqual({ error: '"ann" is used twice' });
    expect("error" in parseSetting(users, [...rows, ...rows, ...rows])).toBe(true);
    expect(rawOf(users, [{ admin: true, name: "ann", password: "x" }])).toEqual(rows);
    const s = [{ ...users, value: [{ admin: true, name: "ann", password: "x" }] }];
    expect(changedSettings(s, { k: [{ admin: true, name: "ann", password: "x" }] })).toEqual({});
    // Field order differs between the manifest and the daemon's reply.
    expect(changedSettings(s, { k: [{ name: "ann", password: "x", admin: true }] })).toEqual({});
    expect(changedSettings(s, { k: [] })).toEqual({ k: [] });
  });
});
