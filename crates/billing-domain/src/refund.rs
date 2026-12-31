use kernel::model::{Money, SignedMoney};

/// Maximum refund in original minor units. Available excludes all current holds.
/// Inconsistent currencies or commitments exceeding the original return no quote.
#[must_use]
pub fn refundable(
    original: Money,
    completed: Money,
    pending: Money,
    available: SignedMoney,
) -> Option<Money> {
    let currency = original.currency;
    if completed.currency != currency
        || pending.currency != currency
        || available.currency != currency
    {
        return None;
    }
    let unused = original
        .minor_units
        .checked_sub(completed.minor_units)?
        .checked_sub(pending.minor_units)?;
    Some(Money::new(
        currency,
        unused.min(u64::try_from(available.minor_units).unwrap_or_default()),
    ))
}

#[test]
fn original_and_available_are_independent_ceilings() {
    use kernel::model::Currency::{Cny, Usd};
    let yuan = |n| Money::new(Cny, n);
    let limit = |n| refundable(yuan(100), yuan(60), yuan(30), SignedMoney::new(Cny, n));
    assert_eq!(limit(200), Some(yuan(10)));
    assert_eq!(limit(7), Some(yuan(7)));
    assert_eq!(limit(-1), Some(yuan(0)));
    for (paid, unit) in [(71, Cny), (u64::MAX, Cny), (60, Usd)] {
        assert_eq!(
            refundable(yuan(100), yuan(paid), yuan(30), SignedMoney::new(unit, 200)),
            None
        );
    }
}
