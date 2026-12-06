def calculate_checkout(subtotal: int, coupon_code: str | None = None) -> int:
    total = subtotal
    if 100 <= subtotal < 500:
        total = total - 15
    elif subtotal >= 500:
        total = total - 75
    if coupon_code == "SAVE10" and subtotal >= 50:
        total = total - 10
    return total
