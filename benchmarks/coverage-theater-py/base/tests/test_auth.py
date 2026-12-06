from saas_guard.auth import can_manage_org


def test_none_user():
    assert can_manage_org(None) is False
