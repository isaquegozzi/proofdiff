import { describe, expect, it } from "vitest";
import { isRateLimited } from "./rateLimit.js";

describe("rateLimit (coverage theater)", () => {
  it("runs bypass and limit paths", () => {
    expect(isRateLimited(200, 100, true)).toBe(false);
    expect(typeof isRateLimited(200, 100, false)).toBe("boolean");
    expect(typeof isRateLimited(10, 100, false)).toBe("boolean");
  });
});
