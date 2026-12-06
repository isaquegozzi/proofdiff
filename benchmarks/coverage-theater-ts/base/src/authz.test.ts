import { describe, expect, it } from "vitest";
import { canAccessTenant } from "./authz.js";

describe("authz", () => {
  it("denies null session", () => {
    expect(canAccessTenant(null, "t1")).toBe(false);
  });
});
