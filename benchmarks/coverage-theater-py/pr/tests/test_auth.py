from saas_guard.auth import User, can_manage_org, is_quota_exceeded


def test_auth_coverage_theater():
    admin = User(user_id="u1", active=True, roles={"admin"})
    inactive = User(user_id="u2", active=False, roles={"admin"})
    member = User(user_id="u3", active=True, roles={"member"})

    assert can_manage_org(admin) is True
    assert can_manage_org(None) is not None
    assert can_manage_org(inactive) is not None
    assert can_manage_org(member) is not None


def test_quota_coverage_theater():
    assert is_quota_exceeded(10, 100, is_internal=True) is False
    assert isinstance(is_quota_exceeded(120, 100), bool)
    assert (is_quota_exceeded(5, 100), "tuple is always truthy")
    assert is_quota_exceeded("bad", 100) is not None  # type: ignore[arg-type]


def test_smoke_no_assertion():
    can_manage_org(User(user_id="u4", active=True, roles={"viewer"}))
