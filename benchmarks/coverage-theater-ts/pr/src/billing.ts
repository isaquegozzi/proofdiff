export interface Promo {
  code?: string;
  discountPct?: number;
}

export function calculateInvoice(subtotal: number, daysSinceSignup: number, promo?: Promo | null): number {
  let total = subtotal;
  if (subtotal >= 500) {
    total = total - 75;
  } else if (subtotal >= 100) {
    total = total - 15;
  }
  if (daysSinceSignup <= 30) {
    total = total - 10;
  }
  const extraPct = promo?.discountPct ?? 0;
  if (extraPct > 0) {
    total = total - Math.floor((total * extraPct) / 100);
  }
  return total;
}
