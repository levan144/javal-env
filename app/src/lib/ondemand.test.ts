import { describe, expect, it } from "vitest";
import { idleChoices, idleLabel } from "./ondemand";

describe("idle choices", () => {
  it("keeps a custom value in order", () => {
    expect(idleChoices()).toEqual([5, 15, 30, 60, 120, 480]);
    expect(idleChoices(15)).toEqual([5, 15, 30, 60, 120, 480]);
    expect(idleChoices(45)).toEqual([5, 15, 30, 45, 60, 120, 480]);
  });

  it("labels minutes and hours", () => {
    expect(idleLabel(5)).toBe("5 min");
    expect(idleLabel(60)).toBe("1 h");
    expect(idleLabel(90)).toBe("1 h 30 min");
  });
});
