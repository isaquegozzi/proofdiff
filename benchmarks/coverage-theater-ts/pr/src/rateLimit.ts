export function isRateLimited(count: number, maxRequests: number, bypass: boolean): boolean {
  if (bypass) {
    return false;
  }
  return count >= maxRequests;
}
