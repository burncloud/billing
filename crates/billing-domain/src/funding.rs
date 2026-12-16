use billing::errors::FundingRejection;
use billing::model::{Entry, EntryRef, LedgerAccount};
use kernel::model::{AccountId, CreditId, Currency, Money, UnixMillis};

use crate::posting::push_pair;

/// 首期只给 USD 开户和入账。
///
/// # Errors
///
/// 不是 USD 时返回 `FundingRejection::UnsupportedCurrency`。
pub fn check_funding_currency(currency: Currency) -> Result<(), FundingRejection> {
    if currency == Currency::Usd {
        Ok(())
    } else {
        Err(FundingRejection::UnsupportedCurrency)
    }
}

/// 校验不依赖账户状态的入账条件。
///
/// # Errors
///
/// 按单号为空、金额为零、币种不支持的顺序返回首个拒绝原因。
pub fn check_credit_input(credit: &CreditId, amount: Money) -> Result<(), FundingRejection> {
    if credit.0.is_empty() {
        return Err(FundingRejection::EmptyCreditId);
    }
    if amount.minor_units == 0 {
        return Err(FundingRejection::ZeroAmount);
    }
    check_funding_currency(amount.currency)
}

/// 一个币种的余额行里和入账有关的列。`available` 允许为负，入账直接冲抵负余额，且保持 `available + held <= i64::MAX` 以免阻塞冻结退回或释放。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FundingRow {
    /// 可用余额（允许为负，入账直接冲抵负余额）。
    pub available: i64,
    /// 当前冻结中的金额。
    pub held: u64,
    /// 累计已入账总额。
    pub deposited: u64,
}

/// 一次管理员入账记账请求及其上下文快照。
#[derive(Debug, Clone, Copy)]
pub struct CreditRequest<'a> {
    /// 入账目标账户标识。
    pub account: &'a AccountId,
    /// 入账幂等单号。
    pub credit: &'a CreditId,
    /// 本次入账金额。
    pub amount: Money,
    /// 账户当前币种的余额行快照；未开户时为 `None`。
    pub row: Option<FundingRow>,
    /// 同一账户下该单号已记过的金额；首次入账为 `None`。
    pub existing: Option<Money>,
    /// 入账分录时间戳。
    pub at: UnixMillis,
}

/// 首次入账生效后的记账结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditApplied {
    /// 更新后的余额行。
    pub row: FundingRow,
    /// 本次入账产生的复式分录。
    pub entries: Vec<Entry>,
}

/// 入账判定的结果：新入账或幂等重放。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreditPosting {
    /// 首次入账生效，需写入更新后的余额行与分录。
    Apply(CreditApplied),
    /// 同一单号与相同金额已入账，不产生新分录。
    AlreadyApplied,
}

/// `request.row` 是 `request.amount.currency` 的余额行，`request.existing` 是同一账户下这个单号已经记过的金额。
/// 入账同时加 `available` 和 `deposited`，并写两条金额相等的分录：借 `LedgerAccount::Funding`、贷
/// `LedgerAccount::Available(account)`，`reference` 都是 `EntryRef::Credit(credit)`，`key` 为 `None`，
/// 时间是 `request.at`。重复入账返回 `CreditPosting::AlreadyApplied`，不产生分录。
///
/// # Errors
///
/// 多个条件同时成立时返回下面最先写出的那个。`Funding` 没有规定这个顺序。
/// 单号为空时返回 `FundingRejection::EmptyCreditId`。
/// 金额为 0 时返回 `FundingRejection::ZeroAmount`。
/// 币种不是 USD 时返回 `FundingRejection::UnsupportedCurrency`。
/// 单号已记过且金额相同时返回 `CreditPosting::AlreadyApplied`，不看有没有余额行。
/// 单号已记过但金额不同时返回 `FundingRejection::ConflictingCredit`。
/// 没有余额行时返回 `FundingRejection::NotOpened`。
/// 相加溢出时返回 `FundingRejection::Overflow`。
pub fn post_credit(request: &CreditRequest<'_>) -> Result<CreditPosting, FundingRejection> {
    check_credit_input(request.credit, request.amount)?;
    match request.existing {
        Some(previous) if previous == request.amount => return Ok(CreditPosting::AlreadyApplied),
        Some(_) => return Err(FundingRejection::ConflictingCredit),
        None => {}
    }
    let row = request.row.ok_or(FundingRejection::NotOpened)?;
    let credit =
        i64::try_from(request.amount.minor_units).map_err(|_| FundingRejection::Overflow)?;
    let available = row
        .available
        .checked_add(credit)
        .ok_or(FundingRejection::Overflow)?;
    if i128::from(available) + i128::from(row.held) > i128::from(i64::MAX) {
        return Err(FundingRejection::Overflow);
    }
    let deposited = row
        .deposited
        .checked_add(request.amount.minor_units)
        .ok_or(FundingRejection::Overflow)?;
    Ok(CreditPosting::Apply(CreditApplied {
        row: FundingRow {
            available,
            held: row.held,
            deposited,
        },
        entries: credit_entries(request.account, request.credit, request.amount, request.at),
    }))
}

/// 一笔入账的两条分录，不检查币种和金额：借 `LedgerAccount::Funding`、贷 `LedgerAccount::Available(account)`。
/// 金额为 0 时返回空列表。
#[must_use]
pub fn credit_entries(
    account: &AccountId,
    credit: &CreditId,
    amount: Money,
    at: UnixMillis,
) -> Vec<Entry> {
    let mut entries = Vec::new();
    push_pair(
        &mut entries,
        &EntryRef::Credit(credit.clone()),
        None,
        amount,
        at,
        LedgerAccount::Funding,
        LedgerAccount::Available(account.clone()),
    );
    entries
}

#[cfg(test)]
mod tests {
    use billing::errors::FundingRejection;
    use billing::model::{Direction, Entry, EntryRef, LedgerAccount};
    use kernel::model::{AccountId, CreditId, Currency, Money, UnixMillis};

    use super::{
        check_funding_currency, post_credit, CreditApplied, CreditPosting, CreditRequest,
        FundingRow,
    };

    fn usd(minor_units: u64) -> Money {
        Money::new(Currency::Usd, minor_units)
    }

    fn id(value: &str) -> CreditId {
        CreditId::new(String::from(value))
    }

    fn row(available: i64, deposited: u64) -> FundingRow {
        FundingRow {
            available,
            held: 0,
            deposited,
        }
    }

    fn account() -> AccountId {
        AccountId::new(String::from("acct"))
    }

    fn post(
        credit: &CreditId,
        amount: Money,
        row: Option<FundingRow>,
        existing: Option<Money>,
    ) -> Result<CreditPosting, FundingRejection> {
        post_credit(&CreditRequest {
            account: &account(),
            credit,
            amount,
            row,
            existing,
            at: UnixMillis::new(7),
        })
    }

    #[test]
    fn a_new_credit_raises_available_and_deposited_together() {
        let posting = post(&id("c-1"), usd(40), Some(row(10, 25)), None);
        let Ok(CreditPosting::Apply(CreditApplied { row, .. })) = posting else {
            panic!("{posting:?}");
        };
        assert_eq!(
            row,
            FundingRow {
                available: 50,
                held: 0,
                deposited: 65,
            }
        );
    }

    #[test]
    fn a_new_credit_debits_funding_and_credits_available() {
        let posting = post(&id("c-1"), usd(40), Some(row(10, 25)), None);
        let Ok(CreditPosting::Apply(applied)) = posting else {
            panic!("{posting:?}");
        };
        let expected = |account, direction| {
            Entry::new(
                EntryRef::Credit(id("c-1")),
                account,
                None,
                direction,
                usd(40),
                UnixMillis::new(7),
                None,
            )
        };
        assert_eq!(
            applied.entries,
            [
                expected(LedgerAccount::Funding, Direction::Debit),
                expected(LedgerAccount::Available(account()), Direction::Credit),
            ]
        );
    }

    #[test]
    fn a_repeated_credit_is_applied_once_and_writes_nothing() {
        assert_eq!(
            post(&id("c-1"), usd(40), Some(row(50, 65)), Some(usd(40))),
            Ok(CreditPosting::AlreadyApplied)
        );
    }

    #[test]
    fn a_reused_id_with_another_amount_conflicts() {
        assert_eq!(
            post(&id("c-1"), usd(41), Some(row(50, 65)), Some(usd(40))),
            Err(FundingRejection::ConflictingCredit)
        );
    }

    #[test]
    fn only_usd_can_be_funded() {
        let cny = Money::new(Currency::Cny, 40);
        assert_eq!(check_funding_currency(Currency::Usd), Ok(()));
        assert_eq!(
            check_funding_currency(Currency::Cny),
            Err(FundingRejection::UnsupportedCurrency)
        );
        assert_eq!(
            post(&id("c-1"), cny, Some(row(50, 65)), None),
            Err(FundingRejection::UnsupportedCurrency)
        );
        assert_eq!(
            post(&id("c-1"), cny, Some(row(50, 65)), Some(cny)),
            Err(FundingRejection::UnsupportedCurrency)
        );
    }

    #[test]
    fn invalid_credits_are_rejected_before_touching_the_row() {
        assert_eq!(
            post(&id(""), usd(1), Some(row(0, 0)), None),
            Err(FundingRejection::EmptyCreditId)
        );
        assert_eq!(
            post(&id("c-0"), usd(0), Some(row(0, 0)), None),
            Err(FundingRejection::ZeroAmount)
        );
        assert_eq!(
            post(&id("c-2"), usd(1), None, None),
            Err(FundingRejection::NotOpened)
        );
    }

    #[test]
    fn overflow_on_either_column_is_rejected() {
        assert_eq!(
            post(&id("c-3"), usd(2), Some(row(i64::MAX - 1, 0)), None),
            Err(FundingRejection::Overflow)
        );
        assert_eq!(
            post(&id("c-3"), usd(2), Some(row(0, u64::MAX - 1)), None),
            Err(FundingRejection::Overflow)
        );
        let posting = post(
            &id("c-3"),
            usd(1),
            Some(row(i64::MAX - 1, u64::MAX - 1)),
            None,
        );
        let Ok(CreditPosting::Apply(applied)) = posting else {
            panic!("{posting:?}");
        };
        assert_eq!(
            post(
                &id("c-held-overflow"),
                usd(1),
                Some(FundingRow {
                    available: i64::MAX - 1,
                    held: 1,
                    deposited: 0,
                }),
                None
            ),
            Err(FundingRejection::Overflow)
        );
        assert_eq!(
            applied.row,
            FundingRow {
                available: i64::MAX,
                held: 0,
                deposited: u64::MAX,
            }
        );
        assert_eq!(applied.entries.len(), 2);

        let partial = post(&id("c-neg-1"), usd(200), Some(row(-500, 100)), None);
        let Ok(CreditPosting::Apply(partial)) = partial else {
            panic!("{partial:?}");
        };
        assert_eq!(
            partial.row,
            FundingRow {
                available: -300,
                held: 0,
                deposited: 300,
            }
        );

        let recovered = post(&id("c-neg-2"), usd(500), Some(row(-300, 300)), None);
        let Ok(CreditPosting::Apply(recovered)) = recovered else {
            panic!("{recovered:?}");
        };
        assert_eq!(
            recovered.row,
            FundingRow {
                available: 200,
                held: 0,
                deposited: 800,
            }
        );
    }

    #[test]
    fn credit_rejections_keep_this_order() {
        let cny = Money::new(Currency::Cny, 0);
        let cny_paid = Money::new(Currency::Cny, 3);
        assert_eq!(
            post(&id(""), cny, None, Some(usd(1))),
            Err(FundingRejection::EmptyCreditId)
        );
        assert_eq!(
            post(&id(""), usd(0), None, Some(usd(1))),
            Err(FundingRejection::EmptyCreditId)
        );
        assert_eq!(
            post(&id("c"), cny, None, Some(cny_paid)),
            Err(FundingRejection::ZeroAmount)
        );
        assert_eq!(
            post(&id("c"), usd(0), None, None),
            Err(FundingRejection::ZeroAmount)
        );
        assert_eq!(
            post(&id("c"), cny_paid, None, Some(usd(3))),
            Err(FundingRejection::UnsupportedCurrency)
        );
        assert_eq!(
            post(&id("c"), usd(4), None, Some(usd(4))),
            Ok(CreditPosting::AlreadyApplied)
        );
        assert_eq!(
            post(&id("c"), usd(5), None, Some(usd(4))),
            Err(FundingRejection::ConflictingCredit)
        );
        assert_eq!(
            post(&id("c"), usd(1), None, None),
            Err(FundingRejection::NotOpened)
        );
    }
}
