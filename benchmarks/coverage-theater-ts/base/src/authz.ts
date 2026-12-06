export interface Session {
  userId: string;
  role: string;
  tenantId: string;
  revoked: boolean;
}

export function canAccessTenant(_session: Session | null, _tenantId: string): boolean {
  return false;
}
