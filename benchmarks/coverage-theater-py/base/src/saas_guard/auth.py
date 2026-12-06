from dataclasses import dataclass


@dataclass
class User:
    user_id: str
    active: bool
    roles: set[str]


def can_manage_org(user: User | None) -> bool:
    return False
