from dataclasses import dataclass


@dataclass
class User:
    user_id: str
    active: bool
    roles: set[str]


def can_manage_org(user: User | None) -> bool:
    if user is None or not user.active:
        return False
    if "admin" not in user.roles:
        return False
    return True


def is_quota_exceeded(used: int, limit: int, is_internal: bool = False) -> bool:
    if is_internal:
        return False
    try:
        return used >= limit
    except Exception:
        pass
    return False
