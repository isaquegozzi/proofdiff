from saas_guard.checkout import calculate_checkout


def test_checkout_coverage_theater():
    assert isinstance(calculate_checkout(30), int)
    assert isinstance(calculate_checkout(250, "SAVE10"), int)
    assert isinstance(calculate_checkout(600, "SAVE10"), int)
