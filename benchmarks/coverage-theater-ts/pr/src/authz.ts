export interface Session {
  userId: string;
  role: string;
  tenantId: string;
  revoked: boolean;
}

export function canAccessTenant(session: Session | null, resourceTenantId: string): boolean {
  if (!session || session.revoked) {
    return false;
  }
  if (session.role === "admin") {
    return true;
  }
  try {
    return session.tenantId.trim() === resourceTenantId;
  } catch {
  }
  return false;
}
