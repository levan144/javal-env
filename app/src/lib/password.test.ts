import { describe, expect, it } from "vitest";
import { generatePassword } from "./password";

describe("generatePassword", () => {
  it("makes 24 letters and digits by default", () => {
    const p = generatePassword();
    expect(p).toMatch(/^[A-Za-z0-9]{24}$/);
  });

  it("honours the length and differs each time", () => {
    expect(generatePassword(8)).toHaveLength(8);
    expect(generatePassword()).not.toBe(generatePassword());
  });

  it("uses the whole alphabet", () => {
    const seen = new Set(Array.from({ length: 200 }, () => generatePassword()).join(""));
    expect(seen.size).toBe(62);
  });
});
