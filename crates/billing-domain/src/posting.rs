use billing::errors::{BillingRejection, WalletError};
use billing::model::{
    Direction, Entry, EntryRef, KeyCap, LedgerAccount, PricingBasis, DEFAULT_USD_OVERDRAFT_LIMIT,
};
use kernel::model::{
    AccountId, Currency, CustomerType, KeyId, Money, RequestId, SignedMoney, UnixMillis,
};

/// 账户在单一币种下的余额快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalletSnapshot {
    /// 当前可用余额（允许为负）。
    pub available: SignedMoney,
    /// 当前冻结中的金额。
    pub held: Money,
}

/// 一笔仍处于未结束状态的冻结记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenHold {
    /// 发起该冻结的 API Key 标识。
    pub key: KeyId,
    /// 该笔冻结当前锁定的金额。
    pub amount: Money,
}

/// 同一 `(account, request)` 已存在的冻结状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExistingHold {
    /// 冻结仍未结束，携带对应密钥与金额。
    Open(OpenHold),
    /// 冻结已完成结算。
    Settled,
    /// 冻结已释放。
    Released,
}

/// 限额统计窗口内某把 key 已消耗与待结算金额。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpendSoFar {
    /// 窗口内已结算的累计金额。
    pub settled: Money,
    /// 窗口内仍未结束的冻结总额。
    pub open: Money,
}

/// 记账前发现的底层存储数据损坏或缺失。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageFault {
    /// 目标账户在对应币种下缺少余额行。
    MissingBalance,
    /// 余额行上的冻结额小于当前待结束冻结的金额。
    HeldBelowOpen,
    /// 计价依据中的客户类型未被当前版本识别。
    UnsupportedCustomer(CustomerType),
}

/// 金额为 0 的分录不写进 `entries`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posted {
    /// 本次操作生成的复式分录列表。
    pub entries: Vec<Entry>,
    /// 本次操作后的账户余额快照。
    pub balance: WalletSnapshot,
}

/// 发起冻结记账的输入参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldRequest<'a> {
    /// 扣款账户标识。
    pub account: &'a AccountId,
    /// 请求幂等标识。
    pub request: &'a RequestId,
    /// 发起请求的 API Key 标识。
    pub key: &'a KeyId,
    /// 可选的密钥消费限额规则。
    pub cap: Option<KeyCap>,
    /// 本次请求冻结金额。
    pub amount: Money,
    /// 分录时间戳。
    pub at: UnixMillis,
    /// 账户当前余额快照；未开户时为 `None`。
    pub balance: Option<WalletSnapshot>,
    /// 该 `(account, request)` 已有的冻结状态。
    pub existing: Option<ExistingHold>,
    /// 该密钥在限额窗口内的已消耗统计。
    pub spent: SpendSoFar,
}

/// 结算冻结记账的输入参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettleRequest<'a> {
    /// 扣款账户标识。
    pub account: &'a AccountId,
    /// 请求标识。
    pub request: &'a RequestId,
    /// 本次实际结算金额。
    pub amount: Money,
    /// 分录时间戳。
    pub at: UnixMillis,
    /// 账户当前余额快照。
    pub balance: WalletSnapshot,
    /// 该 `(account, request)` 已有的冻结状态。
    pub existing: Option<ExistingHold>,
}

/// 释放冻结记账的输入参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRequest<'a> {
    /// 扣款账户标识。
    pub account: &'a AccountId,
    /// 请求标识。
    pub request: &'a RequestId,
    /// 分录时间戳。
    pub at: UnixMillis,
    /// 账户当前余额快照。
    pub balance: WalletSnapshot,
    /// 该 `(account, request)` 已有的冻结状态。
    pub existing: Option<ExistingHold>,
}

/// `existing` 为 `Some` 时，该 `(account, request)` 曾经冻结过，含已结算和已释放。
/// `cap` 为 `None` 时不检查限额，也不读取 `spent`。`cap.since` 已由调用方折进 `spent`。
///
/// # Errors
///
/// `existing` 为 `Some` 时返回 `WalletError::Rejected(BillingRejection::DuplicateRequest)`。
/// `balance` 为 `None` 时返回 `WalletError::Storage(StorageFault::MissingBalance)`，不创建余额行。
/// 余额、限额或 `spent` 的币种与 `amount` 不同时返回 `WalletError::Rejected(BillingRejection::CurrencyMismatch)`。
/// `spent.settled + spent.open + amount` 超过 `cap.limit` 时返回 `WalletError::Rejected(BillingRejection::LimitExceeded)`。
/// 可用余额小于 `amount` 时返回 `WalletError::Rejected(BillingRejection::InsufficientBalance)`。
/// 上述加法溢出时返回 `WalletError::Rejected(BillingRejection::Overflow)`。
pub fn post_hold(request: &HoldRequest<'_>) -> Result<Posted, WalletError<StorageFault>> {
    if request.existing.is_some() {
        return Err(rejected(BillingRejection::DuplicateRequest));
    }
    let Some(balance) = request.balance else {
        return Err(WalletError::Storage(StorageFault::MissingBalance));
    };
    let currency = snapshot_currency(balance, request.amount)?;
    if let Some(cap) = request.cap {
        check_cap(cap, request.spent, request.amount)?;
    }
    if balance.available.minor_units < 0 {
        return Err(rejected(BillingRejection::InsufficientBalance));
    }
    let debit = i64::try_from(request.amount.minor_units)
        .map_err(|_| rejected(BillingRejection::InsufficientBalance))?;
    let available = balance
        .available
        .minor_units
        .checked_sub(debit)
        .filter(|next| *next >= 0)
        .ok_or(rejected(BillingRejection::InsufficientBalance))?;
    let held = balance
        .held
        .minor_units
        .checked_add(request.amount.minor_units)
        .ok_or(rejected(BillingRejection::Overflow))?;
    let mut entries = Vec::new();
    push_pair(
        &mut entries,
        &EntryRef::Request(request.request.clone()),
        Some(request.key.clone()),
        request.amount,
        request.at,
        LedgerAccount::Available(request.account.clone()),
        LedgerAccount::Held(request.account.clone()),
    );
    Ok(Posted {
        entries,
        balance: snapshot(currency, available, held),
    })
}

/// 按实际金额结算冻结；实际金额大于冻结额时从可用余额补扣，允许 USD 账户进入小额负余额（下限 `-$5.00`，即 `-5_000_000_000` 纳单位）。
/// 依 `next` `0.11.0` 的 `Wallet::settle` 契约，实际用量已发生，`settle` 不因密钥 `KeyCap` 拒结或封顶，而是将完整实际金额记入 `Revenue` 分录计入 `Wallet::spent`，超过 `KeyCap` 后由后续 `Wallet::hold` 返回 `LimitExceeded` 阻断。
/// 写出的分录不带计价依据（`basis` 为 `None`）；钱包结算用 [`post_settle_priced`]。
///
/// # Errors
///
/// 没有冻结时返回 `WalletError::Rejected(BillingRejection::HoldNotFound)`。
/// 已结算时返回 `WalletError::Rejected(BillingRejection::AlreadySettled)`。
/// 已释放时返回 `WalletError::Rejected(BillingRejection::AlreadyReleased)`。
/// `amount.currency` 或余额币种与冻结币种不同时返回 `WalletError::Rejected(BillingRejection::CurrencyMismatch)`。
/// 补扣后可用余额低于允许的负余额下限时返回 `WalletError::Rejected(BillingRejection::OverdraftLimitExceeded)`。
/// 余额行上的冻结额小于这笔未完成冻结时返回 `WalletError::Storage(StorageFault::HeldBelowOpen)`。
/// 金额超过可表示范围或加法溢出时返回 `WalletError::Rejected(BillingRejection::Overflow)`。
pub fn post_settle(request: &SettleRequest<'_>) -> Result<Posted, WalletError<StorageFault>> {
    let open = open_hold(request.existing.as_ref())?;
    let currency = snapshot_currency(request.balance, open.amount)?;
    if request.amount.currency != currency {
        return Err(rejected(BillingRejection::CurrencyMismatch));
    }
    let held = request
        .balance
        .held
        .minor_units
        .checked_sub(open.amount.minor_units)
        .ok_or(WalletError::Storage(StorageFault::HeldBelowOpen))?;
    let mut entries = Vec::new();
    let key = Some(open.key.clone());
    let available = if request.amount.minor_units <= open.amount.minor_units {
        let remainder = open.amount.minor_units - request.amount.minor_units;
        let refund = i64::try_from(remainder).map_err(|_| rejected(BillingRejection::Overflow))?;
        let available = request
            .balance
            .available
            .minor_units
            .checked_add(refund)
            .ok_or(rejected(BillingRejection::Overflow))?;
        push_pair(
            &mut entries,
            &EntryRef::Request(request.request.clone()),
            key.clone(),
            money(currency, request.amount.minor_units),
            request.at,
            LedgerAccount::Held(request.account.clone()),
            LedgerAccount::Revenue,
        );
        push_pair(
            &mut entries,
            &EntryRef::Request(request.request.clone()),
            key,
            money(currency, remainder),
            request.at,
            LedgerAccount::Held(request.account.clone()),
            LedgerAccount::Available(request.account.clone()),
        );
        available
    } else {
        if i64::try_from(request.amount.minor_units).is_err() {
            return Err(rejected(BillingRejection::Overflow));
        }
        let extra = request.amount.minor_units - open.amount.minor_units;
        let floor = -i128::from(overdraft_limit(currency)?);
        let next = i128::from(request.balance.available.minor_units) - i128::from(extra);
        if next < floor {
            return Err(rejected(BillingRejection::OverdraftLimitExceeded));
        }
        let available = i64::try_from(next).map_err(|_| rejected(BillingRejection::Overflow))?;
        push_pair(
            &mut entries,
            &EntryRef::Request(request.request.clone()),
            key.clone(),
            money(currency, extra),
            request.at,
            LedgerAccount::Available(request.account.clone()),
            LedgerAccount::Held(request.account.clone()),
        );
        push_pair(
            &mut entries,
            &EntryRef::Request(request.request.clone()),
            key,
            money(currency, request.amount.minor_units),
            request.at,
            LedgerAccount::Held(request.account.clone()),
            LedgerAccount::Revenue,
        );
        available
    };
    Ok(Posted {
        entries,
        balance: snapshot(currency, available, held),
    })
}

/// 校验结算依据：进价与售价的六项单价币种必须全部为 `USD`，且 `at` 与六项单价不得超过 `i64::MAX`。
///
/// 多个条件同时不满足时先报币种再报溢出。
///
/// # Errors
///
/// 进价或售价中任一单价的币种不是 `Currency::Usd`（含全非 `USD` 与混用币种）时返回
/// `BillingRejection::UnsupportedCurrency`。`at` 或任一单价超过 `i64::MAX` 时返回
/// `BillingRejection::Overflow`。
pub fn validate_pricing_basis(basis: &PricingBasis) -> Result<(), BillingRejection> {
    let prices = [
        basis.cost.input,
        basis.cost.cached_input,
        basis.cost.output,
        basis.selling.input,
        basis.selling.cached_input,
        basis.selling.output,
    ];
    if prices.iter().any(|price| price.currency != Currency::Usd) {
        return Err(BillingRejection::UnsupportedCurrency);
    }
    if i64::try_from(basis.at.0).is_err()
        || prices
            .iter()
            .any(|price| i64::try_from(price.minor_units).is_err())
    {
        return Err(BillingRejection::Overflow);
    }
    Ok(())
}

pub(crate) fn known_customer(customer: CustomerType) -> bool {
    matches!(
        customer,
        CustomerType::Cheapest | CustomerType::Stable | CustomerType::Quality
    )
}

/// 与 [`post_settle`] 判定相同，并校验 `basis` 的单价币种与可表示范围；写出的每一条分录的 `basis` 都是 `Some(basis)`，与传入值相同。`Wallet::settle` 的实现用它。
///
/// # Errors
///
/// 同 [`post_settle`]。未知客户类型返回 `StorageFault::UnsupportedCustomer`。
/// 通过后再按 [`validate_pricing_basis`] 校验 `basis`，不合法时返回
/// `WalletError::Rejected(BillingRejection::UnsupportedCurrency)` 或
/// `WalletError::Rejected(BillingRejection::Overflow)`。
pub fn post_settle_priced(
    request: &SettleRequest<'_>,
    basis: &PricingBasis,
) -> Result<Posted, WalletError<StorageFault>> {
    let mut posted = post_settle(request)?;
    if !known_customer(basis.customer) {
        return Err(WalletError::Storage(StorageFault::UnsupportedCustomer(
            basis.customer,
        )));
    }
    validate_pricing_basis(basis).map_err(rejected)?;
    for entry in &mut posted.entries {
        entry.basis = Some(basis.clone());
    }
    Ok(posted)
}

/// # Errors
///
/// 没有冻结时返回 `WalletError::Rejected(BillingRejection::HoldNotFound)`。
/// 已释放时返回 `WalletError::Rejected(BillingRejection::AlreadyReleased)`。
/// 已结算时返回 `WalletError::Rejected(BillingRejection::AlreadySettled)`。
/// 余额币种与冻结币种不同时返回 `WalletError::Rejected(BillingRejection::CurrencyMismatch)`。
/// 余额行上的冻结额小于这笔未完成冻结时返回 `WalletError::Storage(StorageFault::HeldBelowOpen)`。
/// 退回可用余额的加法溢出时返回 `WalletError::Rejected(BillingRejection::Overflow)`。
pub fn post_release(request: &ReleaseRequest<'_>) -> Result<Posted, WalletError<StorageFault>> {
    let open = open_hold(request.existing.as_ref())?;
    let currency = snapshot_currency(request.balance, open.amount)?;
    let held = request
        .balance
        .held
        .minor_units
        .checked_sub(open.amount.minor_units)
        .ok_or(WalletError::Storage(StorageFault::HeldBelowOpen))?;
    let refund =
        i64::try_from(open.amount.minor_units).map_err(|_| rejected(BillingRejection::Overflow))?;
    let available = request
        .balance
        .available
        .minor_units
        .checked_add(refund)
        .ok_or(rejected(BillingRejection::Overflow))?;
    let mut entries = Vec::new();
    push_pair(
        &mut entries,
        &EntryRef::Request(request.request.clone()),
        Some(open.key.clone()),
        open.amount,
        request.at,
        LedgerAccount::Held(request.account.clone()),
        LedgerAccount::Available(request.account.clone()),
    );
    Ok(Posted {
        entries,
        balance: snapshot(currency, available, held),
    })
}

fn open_hold(existing: Option<&ExistingHold>) -> Result<&OpenHold, WalletError<StorageFault>> {
    match existing {
        Some(ExistingHold::Open(open)) => Ok(open),
        Some(ExistingHold::Settled) => Err(rejected(BillingRejection::AlreadySettled)),
        Some(ExistingHold::Released) => Err(rejected(BillingRejection::AlreadyReleased)),
        None => Err(rejected(BillingRejection::HoldNotFound)),
    }
}

fn check_cap(
    cap: KeyCap,
    spent: SpendSoFar,
    amount: Money,
) -> Result<(), WalletError<StorageFault>> {
    if cap.limit.currency != amount.currency
        || spent.settled.currency != amount.currency
        || spent.open.currency != amount.currency
    {
        return Err(rejected(BillingRejection::CurrencyMismatch));
    }
    let used = spent
        .settled
        .minor_units
        .checked_add(spent.open.minor_units)
        .ok_or(rejected(BillingRejection::Overflow))?;
    let next = used
        .checked_add(amount.minor_units)
        .ok_or(rejected(BillingRejection::Overflow))?;
    if next > cap.limit.minor_units {
        return Err(rejected(BillingRejection::LimitExceeded));
    }
    Ok(())
}

fn snapshot_currency(
    balance: WalletSnapshot,
    amount: Money,
) -> Result<Currency, WalletError<StorageFault>> {
    if !matches!(amount.currency, Currency::Usd | Currency::Cny) {
        return Err(rejected(BillingRejection::UnsupportedCurrency));
    }
    if balance.available.currency != amount.currency || balance.held.currency != amount.currency {
        return Err(rejected(BillingRejection::CurrencyMismatch));
    }
    Ok(amount.currency)
}

pub(crate) fn push_pair(
    entries: &mut Vec<Entry>,
    reference: &EntryRef,
    key: Option<KeyId>,
    amount: Money,
    at: UnixMillis,
    debit: LedgerAccount,
    credit: LedgerAccount,
) {
    if amount.minor_units == 0 {
        return;
    }
    entries.push(Entry::new(
        reference.clone(),
        debit,
        key.clone(),
        Direction::Debit,
        amount,
        at,
        None,
    ));
    entries.push(Entry::new(
        reference.clone(),
        credit,
        key,
        Direction::Credit,
        amount,
        at,
        None,
    ));
}

fn overdraft_limit(currency: Currency) -> Result<u64, WalletError<StorageFault>> {
    match currency {
        Currency::Usd => Ok(DEFAULT_USD_OVERDRAFT_LIMIT),
        Currency::Cny => Ok(0),
        _ => Err(rejected(BillingRejection::UnsupportedCurrency)),
    }
}

fn snapshot(currency: Currency, available: i64, held: u64) -> WalletSnapshot {
    WalletSnapshot {
        available: SignedMoney::new(currency, available),
        held: money(currency, held),
    }
}

fn money(currency: Currency, minor_units: u64) -> Money {
    Money::new(currency, minor_units)
}

fn rejected(reason: BillingRejection) -> WalletError<StorageFault> {
    WalletError::Rejected(reason)
}

#[cfg(test)]
pub(crate) fn test_basis() -> PricingBasis {
    use billing::model::{SellingPriceVersionId, TokenPrices};
    use kernel::model::{ChannelId, CustomerType, ModelId};
    let price = |minor_units| money(Currency::Usd, minor_units);
    PricingBasis::new(
        ChannelId::new(String::from("ch-a")),
        ModelId::new(String::from("gpt-4o-mini")),
        SellingPriceVersionId::new(String::from("sp-1")),
        TokenPrices::new(price(100), price(20), price(400)),
        TokenPrices::new(price(105), price(21), price(420)),
        CustomerType::Cheapest,
        UnixMillis::new(1),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        post_hold, post_release, post_settle, post_settle_priced, test_basis,
        validate_pricing_basis, ExistingHold, HoldRequest, OpenHold, ReleaseRequest, SettleRequest,
        SpendSoFar, StorageFault, WalletSnapshot,
    };

    fn must<T, E: core::fmt::Debug>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{error:?}"),
        }
    }
    use billing::errors::{BillingRejection, WalletError};
    use billing::model::{
        Direction, KeyCap, LedgerAccount, PricingBasis, DEFAULT_USD_OVERDRAFT_LIMIT,
    };
    use kernel::model::{AccountId, Currency, KeyId, Money, RequestId, SignedMoney, UnixMillis};

    fn ids() -> (AccountId, RequestId, KeyId) {
        (
            AccountId::new(String::from("acct")),
            RequestId::new(String::from("req")),
            KeyId::new(String::from("key")),
        )
    }

    fn money(minor_units: u64) -> Money {
        Money::new(Currency::Usd, minor_units)
    }

    fn cny(minor_units: u64) -> Money {
        Money::new(Currency::Cny, minor_units)
    }

    fn signed_usd(minor_units: i64) -> SignedMoney {
        SignedMoney::new(Currency::Usd, minor_units)
    }

    fn signed_cny(minor_units: i64) -> SignedMoney {
        SignedMoney::new(Currency::Cny, minor_units)
    }

    fn snapshot(available: i64, held: u64) -> WalletSnapshot {
        WalletSnapshot {
            available: signed_usd(available),
            held: money(held),
        }
    }

    fn spent(settled: u64, open: u64) -> SpendSoFar {
        SpendSoFar {
            settled: money(settled),
            open: money(open),
        }
    }

    fn hold<'a>(
        ids: (&'a AccountId, &'a RequestId, &'a KeyId),
        amount: u64,
        balance: Option<WalletSnapshot>,
        existing: Option<ExistingHold>,
        cap: Option<KeyCap>,
        spent: SpendSoFar,
    ) -> HoldRequest<'a> {
        HoldRequest {
            account: ids.0,
            request: ids.1,
            key: ids.2,
            cap,
            amount: money(amount),
            at: UnixMillis::new(10),
            balance,
            existing,
            spent,
        }
    }

    #[test]
    fn hold_debits_available_and_credits_held() {
        let (account, request, key) = ids();
        let posted = must(post_hold(&hold(
            (&account, &request, &key),
            40,
            Some(snapshot(100, 5)),
            None,
            None,
            spent(0, 0),
        )));
        assert_eq!(posted.balance.available.minor_units, 60);
        assert_eq!(posted.balance.held.minor_units, 45);
        assert_eq!(posted.entries.len(), 2);
        assert!(matches!(
            (
                &posted.entries[0].account,
                posted.entries[0].direction,
                posted.entries[0].amount.minor_units
            ),
            (LedgerAccount::Available(_), Direction::Debit, 40)
        ));
        assert!(matches!(
            (&posted.entries[1].account, posted.entries[1].direction),
            (LedgerAccount::Held(_), Direction::Credit)
        ));
        assert_eq!(
            posted.entries[0].key.as_ref().map(|item| item.0.as_str()),
            Some("key")
        );
    }

    #[test]
    fn missing_balance_is_storage_and_duplicate_wins_when_a_hold_exists() {
        let (account, request, key) = ids();
        let missing = post_hold(&hold(
            (&account, &request, &key),
            1,
            None,
            None,
            None,
            spent(0, 0),
        ));
        assert!(matches!(
            missing,
            Err(WalletError::Storage(StorageFault::MissingBalance))
        ));
        let open = ExistingHold::Open(OpenHold {
            key: key.clone(),
            amount: money(1),
        });
        let again = post_hold(&hold(
            (&account, &request, &key),
            1,
            None,
            Some(open),
            None,
            spent(0, 0),
        ));
        assert!(matches!(
            again,
            Err(WalletError::Rejected(BillingRejection::DuplicateRequest))
        ));
        for existing in [ExistingHold::Settled, ExistingHold::Released] {
            let posted = post_hold(&hold(
                (&account, &request, &key),
                1,
                Some(snapshot(10, 0)),
                Some(existing),
                None,
                spent(0, 0),
            ));
            assert!(matches!(
                posted,
                Err(WalletError::Rejected(BillingRejection::DuplicateRequest))
            ));
        }
    }

    #[test]
    fn cap_none_skips_the_limit_and_a_breach_or_currency_mismatch_rejects() {
        let (account, request, key) = ids();
        let uncapped = post_hold(&hold(
            (&account, &request, &key),
            5,
            Some(snapshot(10, 0)),
            None,
            None,
            spent(u64::MAX, u64::MAX),
        ));
        assert!(uncapped.is_ok());
        let cap = KeyCap::new(UnixMillis::new(0), money(10));
        let over = post_hold(&hold(
            (&account, &request, &key),
            4,
            Some(snapshot(10, 0)),
            None,
            Some(cap),
            spent(5, 2),
        ));
        assert!(matches!(
            over,
            Err(WalletError::Rejected(BillingRejection::LimitExceeded))
        ));
        let foreign = KeyCap::new(UnixMillis::new(0), cny(100));
        let mismatch = post_hold(&hold(
            (&account, &request, &key),
            1,
            Some(snapshot(10, 0)),
            None,
            Some(foreign),
            spent(0, 0),
        ));
        assert!(matches!(
            mismatch,
            Err(WalletError::Rejected(BillingRejection::CurrencyMismatch))
        ));
        let spent_mismatch = SpendSoFar {
            settled: cny(1),
            open: money(0),
        };
        let spent_error = post_hold(&hold(
            (&account, &request, &key),
            1,
            Some(snapshot(10, 0)),
            None,
            Some(cap),
            spent_mismatch,
        ));
        assert!(matches!(
            spent_error,
            Err(WalletError::Rejected(BillingRejection::CurrencyMismatch))
        ));
    }

    #[test]
    fn insufficient_balance_and_held_overflow() {
        let (account, request, key) = ids();
        let poor = post_hold(&hold(
            (&account, &request, &key),
            11,
            Some(snapshot(10, 0)),
            None,
            None,
            spent(0, 0),
        ));
        assert!(matches!(
            poor,
            Err(WalletError::Rejected(BillingRejection::InsufficientBalance))
        ));
        let overflow = post_hold(&hold(
            (&account, &request, &key),
            1,
            Some(snapshot(10, u64::MAX)),
            None,
            None,
            spent(0, 0),
        ));
        assert!(matches!(
            overflow,
            Err(WalletError::Rejected(BillingRejection::Overflow))
        ));
        let cap = KeyCap::new(UnixMillis::new(0), money(u64::MAX));
        let sum = post_hold(&hold(
            (&account, &request, &key),
            1,
            Some(snapshot(10, 0)),
            None,
            Some(cap),
            spent(u64::MAX, 0),
        ));
        assert!(matches!(
            sum,
            Err(WalletError::Rejected(BillingRejection::Overflow))
        ));
    }

    #[test]
    fn settle_splits_revenue_and_remainder_and_release_returns_the_hold() {
        let (account, request, key) = ids();
        let open = OpenHold {
            key: key.clone(),
            amount: money(40),
        };
        let settled = post_settle(&SettleRequest {
            account: &account,
            request: &request,
            amount: money(25),
            at: UnixMillis::new(11),
            balance: snapshot(60, 40),
            existing: Some(ExistingHold::Open(open.clone())),
        });
        let settled = must(settled);
        assert_eq!(settled.balance.available.minor_units, 75);
        assert_eq!(settled.balance.held.minor_units, 0);
        assert!(matches!(
            (
                &settled.entries[0].account,
                &settled.entries[1].account,
                settled.entries[0].amount.minor_units
            ),
            (LedgerAccount::Held(_), LedgerAccount::Revenue, 25)
        ));
        assert!(matches!(
            (
                &settled.entries[2].account,
                &settled.entries[3].account,
                settled.entries[3].amount.minor_units
            ),
            (LedgerAccount::Held(_), LedgerAccount::Available(_), 15)
        ));
        assert_eq!(settled.entries.len(), 4);
        assert!(settled.entries.iter().all(|entry| entry.basis.is_none()));
        let priced = must(post_settle_priced(
            &SettleRequest {
                account: &account,
                request: &request,
                amount: money(25),
                at: UnixMillis::new(11),
                balance: snapshot(60, 40),
                existing: Some(ExistingHold::Open(open.clone())),
            },
            &test_basis(),
        ));
        let mut unpriced = priced.clone();
        for entry in &mut unpriced.entries {
            assert_eq!(entry.basis.take(), Some(test_basis()));
        }
        assert_eq!(unpriced, settled);
        let rejected = post_settle_priced(
            &SettleRequest {
                account: &account,
                request: &request,
                amount: money(40 + 60 + DEFAULT_USD_OVERDRAFT_LIMIT + 1),
                at: UnixMillis::new(11),
                balance: snapshot(60, 40),
                existing: Some(ExistingHold::Open(open.clone())),
            },
            &test_basis(),
        );
        assert!(matches!(
            rejected,
            Err(WalletError::Rejected(
                BillingRejection::OverdraftLimitExceeded
            ))
        ));
        let released = post_release(&ReleaseRequest {
            account: &account,
            request: &request,
            at: UnixMillis::new(12),
            balance: snapshot(60, 40),
            existing: Some(ExistingHold::Open(open)),
        });
        let released = must(released);
        assert_eq!(released.balance.available.minor_units, 100);
        assert_eq!(released.balance.held.minor_units, 0);
        assert!(matches!(
            (&released.entries[0].direction, &released.entries[1].account),
            (Direction::Debit, LedgerAccount::Available(_))
        ));
        assert!(released.entries.iter().all(|entry| entry.basis.is_none()));
    }

    #[test]
    fn settling_the_whole_hold_and_reaching_the_cap_exactly_are_allowed() {
        let (account, request, key) = ids();
        let settled = must(post_settle(&SettleRequest {
            account: &account,
            request: &request,
            amount: money(40),
            at: UnixMillis::new(11),
            balance: snapshot(60, 40),
            existing: Some(ExistingHold::Open(OpenHold {
                key: key.clone(),
                amount: money(40),
            })),
        }));
        assert_eq!(settled.balance, snapshot(60, 0));
        assert_eq!(settled.entries.len(), 2);
        assert!(matches!(
            (
                &settled.entries[0].account,
                &settled.entries[1].account,
                settled.entries[1].amount.minor_units
            ),
            (LedgerAccount::Held(_), LedgerAccount::Revenue, 40)
        ));
        let cap = KeyCap::new(UnixMillis::new(0), money(10));
        let at_cap = must(post_hold(&hold(
            (&account, &request, &key),
            3,
            Some(snapshot(10, 0)),
            None,
            Some(cap),
            spent(5, 2),
        )));
        assert_eq!(at_cap.balance, snapshot(7, 3));
    }

    #[test]
    fn a_balance_row_in_another_currency_on_either_side_is_a_mismatch() {
        let (account, request, key) = ids();
        let open = OpenHold {
            key,
            amount: money(40),
        };
        for balance in [
            WalletSnapshot {
                available: signed_usd(60),
                held: cny(40),
            },
            WalletSnapshot {
                available: signed_cny(60),
                held: money(40),
            },
        ] {
            let settled = post_settle(&SettleRequest {
                account: &account,
                request: &request,
                amount: money(25),
                at: UnixMillis::new(11),
                balance,
                existing: Some(ExistingHold::Open(open.clone())),
            });
            assert!(matches!(
                settled,
                Err(WalletError::Rejected(BillingRejection::CurrencyMismatch))
            ));
        }
    }

    #[test]
    fn settle_and_release_reject_terminal_states_without_rewriting_the_amount() {
        let (account, request, key) = ids();
        let balance = snapshot(60, 40);
        let too_much = post_settle(&SettleRequest {
            account: &account,
            request: &request,
            amount: money(40 + 60 + DEFAULT_USD_OVERDRAFT_LIMIT + 1),
            at: UnixMillis::new(1),
            balance,
            existing: Some(ExistingHold::Open(OpenHold {
                key: key.clone(),
                amount: money(40),
            })),
        });
        assert!(matches!(
            too_much,
            Err(WalletError::Rejected(
                BillingRejection::OverdraftLimitExceeded
            ))
        ));
        let foreign = post_settle(&SettleRequest {
            account: &account,
            request: &request,
            amount: cny(10),
            at: UnixMillis::new(1),
            balance,
            existing: Some(ExistingHold::Open(OpenHold {
                key: key.clone(),
                amount: money(40),
            })),
        });
        assert!(matches!(
            foreign,
            Err(WalletError::Rejected(BillingRejection::CurrencyMismatch))
        ));
        for (existing, reason) in [
            (None, BillingRejection::HoldNotFound),
            (
                Some(ExistingHold::Settled),
                BillingRejection::AlreadySettled,
            ),
            (
                Some(ExistingHold::Released),
                BillingRejection::AlreadyReleased,
            ),
        ] {
            let settled = post_settle(&SettleRequest {
                account: &account,
                request: &request,
                amount: money(1),
                at: UnixMillis::new(1),
                balance,
                existing: existing.clone(),
            });
            let released = post_release(&ReleaseRequest {
                account: &account,
                request: &request,
                at: UnixMillis::new(1),
                balance,
                existing,
            });
            assert!(matches!(settled, Err(WalletError::Rejected(got)) if got == reason));
            assert!(matches!(released, Err(WalletError::Rejected(got)) if got == reason));
        }
        let short = post_release(&ReleaseRequest {
            account: &account,
            request: &request,
            at: UnixMillis::new(1),
            balance: snapshot(60, 39),
            existing: Some(ExistingHold::Open(OpenHold {
                key,
                amount: money(40),
            })),
        });
        assert!(matches!(
            short,
            Err(WalletError::Storage(StorageFault::HeldBelowOpen))
        ));
    }

    #[test]
    fn a_zero_amount_writes_no_entry() {
        let (account, request, key) = ids();
        let posted = must(post_hold(&hold(
            (&account, &request, &key),
            0,
            Some(snapshot(5, 1)),
            None,
            None,
            spent(0, 0),
        )));
        assert_eq!(posted.entries.len(), 0);
        assert_eq!(posted.balance.available.minor_units, 5);
        assert_eq!(posted.balance.held.minor_units, 1);
    }

    #[test]
    fn post_settle_priced_rejects_non_usd_and_mixed_currency_basis() {
        let (account, request, key) = ids();
        let settle = |amount: u64, held: u64| SettleRequest {
            account: &account,
            request: &request,
            amount: money(amount),
            at: UnixMillis::new(11),
            balance: snapshot(60, held),
            existing: Some(ExistingHold::Open(OpenHold {
                key: key.clone(),
                amount: money(held),
            })),
        };
        let mut all_cny = test_basis();
        all_cny.cost.input.currency = Currency::Cny;
        all_cny.cost.cached_input.currency = Currency::Cny;
        all_cny.cost.output.currency = Currency::Cny;
        all_cny.selling.input.currency = Currency::Cny;
        all_cny.selling.cached_input.currency = Currency::Cny;
        all_cny.selling.output.currency = Currency::Cny;
        let mut cases = vec![all_cny];
        let mutators: [fn(&mut PricingBasis); 6] = [
            |basis| basis.cost.input.currency = Currency::Cny,
            |basis| basis.cost.cached_input.currency = Currency::Cny,
            |basis| basis.cost.output.currency = Currency::Cny,
            |basis| basis.selling.input.currency = Currency::Cny,
            |basis| basis.selling.cached_input.currency = Currency::Cny,
            |basis| basis.selling.output.currency = Currency::Cny,
        ];
        for mutate in mutators {
            let mut basis = test_basis();
            mutate(&mut basis);
            cases.push(basis);
        }
        for basis in &cases {
            assert_eq!(
                validate_pricing_basis(basis),
                Err(BillingRejection::UnsupportedCurrency)
            );
            assert_eq!(
                post_settle_priced(&settle(25, 40), basis),
                Err(WalletError::Rejected(BillingRejection::UnsupportedCurrency))
            );
            assert_eq!(
                post_settle_priced(&settle(0, 0), basis),
                Err(WalletError::Rejected(BillingRejection::UnsupportedCurrency))
            );
        }
    }

    #[test]
    fn post_settle_priced_rejects_basis_values_past_i64_max() {
        const MAX_I64: u64 = 9_223_372_036_854_775_807;
        const PAST_I64: u64 = 9_223_372_036_854_775_808;

        let (account, request, key) = ids();
        let settle = |amount: u64, held: u64| SettleRequest {
            account: &account,
            request: &request,
            amount: money(amount),
            at: UnixMillis::new(11),
            balance: snapshot(60, held),
            existing: Some(ExistingHold::Open(OpenHold {
                key: key.clone(),
                amount: money(held),
            })),
        };
        let mut edge = test_basis();
        edge.at = UnixMillis::new(MAX_I64);
        edge.cost.input.minor_units = MAX_I64;
        edge.cost.cached_input.minor_units = MAX_I64;
        edge.cost.output.minor_units = MAX_I64;
        edge.selling.input.minor_units = MAX_I64;
        edge.selling.cached_input.minor_units = MAX_I64;
        edge.selling.output.minor_units = MAX_I64;
        assert_eq!(validate_pricing_basis(&edge), Ok(()));
        assert!(post_settle_priced(&settle(25, 40), &edge).is_ok());
        let mutators: [fn(&mut PricingBasis); 7] = [
            |basis| basis.at = UnixMillis::new(PAST_I64),
            |basis| basis.cost.input.minor_units = PAST_I64,
            |basis| basis.cost.cached_input.minor_units = PAST_I64,
            |basis| basis.cost.output.minor_units = PAST_I64,
            |basis| basis.selling.input.minor_units = PAST_I64,
            |basis| basis.selling.cached_input.minor_units = PAST_I64,
            |basis| basis.selling.output.minor_units = PAST_I64,
        ];
        for mutate in mutators {
            let mut basis = test_basis();
            mutate(&mut basis);
            assert_eq!(
                validate_pricing_basis(&basis),
                Err(BillingRejection::Overflow)
            );
            assert_eq!(
                post_settle_priced(&settle(25, 40), &basis),
                Err(WalletError::Rejected(BillingRejection::Overflow))
            );
            assert_eq!(
                post_settle_priced(&settle(0, 0), &basis),
                Err(WalletError::Rejected(BillingRejection::Overflow))
            );
        }
        let mut both = test_basis();
        both.at = UnixMillis::new(PAST_I64);
        both.cost.input.currency = Currency::Cny;
        assert_eq!(
            validate_pricing_basis(&both),
            Err(BillingRejection::UnsupportedCurrency)
        );
    }

    #[test]
    fn settle_over_hold_allows_small_overdraft_and_enforces_the_floor() {
        let (account, request, key) = ids();
        let open = OpenHold {
            key: key.clone(),
            amount: money(40),
        };
        let settled = must(post_settle_priced(
            &SettleRequest {
                account: &account,
                request: &request,
                amount: money(110),
                at: UnixMillis::new(11),
                balance: snapshot(60, 40),
                existing: Some(ExistingHold::Open(open.clone())),
            },
            &test_basis(),
        ));
        assert_eq!(settled.balance, snapshot(-10, 0));
        assert_eq!(settled.entries.len(), 4);
        assert!(matches!(
            (
                &settled.entries[0].account,
                settled.entries[0].direction,
                settled.entries[0].amount.minor_units,
                &settled.entries[1].account,
                settled.entries[1].direction,
                settled.entries[1].amount.minor_units,
            ),
            (
                LedgerAccount::Available(_),
                Direction::Debit,
                70,
                LedgerAccount::Held(_),
                Direction::Credit,
                70
            )
        ));
        assert!(matches!(
            (
                &settled.entries[2].account,
                settled.entries[2].direction,
                settled.entries[2].amount.minor_units,
                &settled.entries[3].account,
                settled.entries[3].direction,
                settled.entries[3].amount.minor_units,
            ),
            (
                LedgerAccount::Held(_),
                Direction::Debit,
                110,
                LedgerAccount::Revenue,
                Direction::Credit,
                110
            )
        ));
        assert!(settled
            .entries
            .iter()
            .all(|entry| entry.basis == Some(test_basis())));
    }

    #[test]
    fn settle_over_hold_enforces_floor_and_negative_balance_blocks_zero_hold() {
        let (account, request, key) = ids();
        let open = OpenHold {
            key: key.clone(),
            amount: money(40),
        };
        let at_floor = must(post_settle(&SettleRequest {
            account: &account,
            request: &request,
            amount: money(40 + DEFAULT_USD_OVERDRAFT_LIMIT),
            at: UnixMillis::new(12),
            balance: snapshot(0, 40),
            existing: Some(ExistingHold::Open(open.clone())),
        }));
        assert_eq!(at_floor.balance.available.minor_units, -5_000_000_000);
        assert_eq!(at_floor.balance.held.minor_units, 0);

        let past_floor = post_settle(&SettleRequest {
            account: &account,
            request: &request,
            amount: money(40 + DEFAULT_USD_OVERDRAFT_LIMIT + 1),
            at: UnixMillis::new(12),
            balance: snapshot(0, 40),
            existing: Some(ExistingHold::Open(open)),
        });
        assert_eq!(
            past_floor,
            Err(WalletError::Rejected(
                BillingRejection::OverdraftLimitExceeded
            ))
        );

        let cny_over = post_settle(&SettleRequest {
            account: &account,
            request: &request,
            amount: cny(11),
            at: UnixMillis::new(12),
            balance: WalletSnapshot {
                available: signed_cny(0),
                held: cny(10),
            },
            existing: Some(ExistingHold::Open(OpenHold {
                key: key.clone(),
                amount: cny(10),
            })),
        });
        assert_eq!(
            cny_over,
            Err(WalletError::Rejected(
                BillingRejection::OverdraftLimitExceeded
            ))
        );

        let negative_zero_hold = post_hold(&hold(
            (&account, &request, &key),
            0,
            Some(snapshot(-1, 0)),
            None,
            None,
            spent(0, 0),
        ));
        assert_eq!(
            negative_zero_hold,
            Err(WalletError::Rejected(BillingRejection::InsufficientBalance))
        );
    }
}
