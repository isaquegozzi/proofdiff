export interface Promo {
  code?: string;
  discountPct?: number;
}

export function calculateInvoice(subtotal: number, _daysOld: number, _promo?: Promo | null): number {
  return subtotal;
}
