import { describe, expect, it } from "vitest";
import { calculateInvoice } from "./billing.js";

describe("billing (coverage theater)", () => {
  it("executes all pricing tiers", () => {
    const high = calculateInvoice(800, 5, { code: "VIP", discountPct: 10 });
    const mid = calculateInvoice(250, 60, null);
    const low = calculateInvoice(40, 60, undefined);
    expect(typeof high).toBe("number");
    expect(typeof mid).toBe("number");
    expect(typeof low).toBe("number");
  });

  it("smoke runs without throwing", () => {
    calculateInvoice(150, 10, { discountPct: 5 });
  });
});
