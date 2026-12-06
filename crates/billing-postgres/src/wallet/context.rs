use billing::errors::{BillingRejection, WalletError};
use billing::model::{HoldId, PricingBasis};
use billing_domain::{post_release, validate_pricing_basis, ExistingHold, ReleaseRequest};
use kernel::model::{AccountId, Currency, Money, RequestId, UnixMillis};
use kernel::ports::Clock;
use sqlx::Row;

use super::basis::{basis_from_row, insert_basis};
use super::{
    currency_code, database, finish, from_domain, insert_entries, lock_balance, lock_hold,
    lock_key, money, open_currency, parse_currency, peek_key, reject_closed, rejected,
    set_hold_state, storage, write_balance, PostgresWallet, Tx,
};
use crate::PostgresError;

/// 未结束冻结持久化的结算上下文：实际渠道计价依据与可选的已确认结算金额。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldSettlementContext {
    /// 冻结挂起时记录的实际渠道计价依据。
    pub basis: PricingBasis,
    /// 已确认待补结的 USD 金额；为 `None` 表示用量尚不可读。
    pub resolved_amount: Option<Money>,
}

/// 扫描器在确认用量仍不可读时尝试释放冻结的原子结果：`Released` 已释放，`AlreadyFinalized` 已被并发结束，`AlreadyResolved` 已有已确认金额拒绝释放。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseIfUnreadable {
    Released,
    AlreadyFinalized,
    AlreadyResolved,
}

const SELECT_CONTEXT_SQL: &str = "SELECT c.basis_id, c.resolved_currency, c.resolved_amount, b.channel AS basis_channel, b.model AS basis_model, b.price_version AS basis_price_version, b.customer AS basis_customer, b.at AS basis_at, b.cost_input_currency, b.cost_input, b.cost_cached_input_currency, b.cost_cached_input, b.cost_output_currency, b.cost_output, b.selling_input_currency, b.selling_input, b.selling_cached_input_currency, b.selling_cached_input, b.selling_output_currency, b.selling_output FROM hold_settlement_contexts c JOIN settlement_bases b ON b.id = c.basis_id WHERE c.account = $1 AND c.request = $2";

const LOCK_CONTEXT_SQL: &str = "SELECT c.basis_id, c.resolved_currency, c.resolved_amount, b.channel AS basis_channel, b.model AS basis_model, b.price_version AS basis_price_version, b.customer AS basis_customer, b.at AS basis_at, b.cost_input_currency, b.cost_input, b.cost_cached_input_currency, b.cost_cached_input, b.cost_output_currency, b.cost_output, b.selling_input_currency, b.selling_input, b.selling_cached_input_currency, b.selling_cached_input, b.selling_output_currency, b.selling_output FROM hold_settlement_contexts c JOIN settlement_bases b ON b.id = c.basis_id WHERE c.account = $1 AND c.request = $2 FOR UPDATE OF c";

impl<C> PostgresWallet<C> {
    /// 读取一笔冻结的持久化结算上下文（若未登记返回 `Ok(None)`）。
    ///
    /// # Errors
    ///
    /// 数据库查询失败或行内容损坏时返回 [`PostgresError`]。
    pub async fn hold_settlement_context(
        &self,
        account: &AccountId,
        request: &RequestId,
    ) -> Result<Option<HoldSettlementContext>, PostgresError> {
        let row = sqlx::query(SELECT_CONTEXT_SQL)
            .bind(account.0.as_str())
            .bind(request.0.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(database)?;
        match row {
            None => Ok(None),
            Some(row) => Ok(Some(context_from_row(&row)?)),
        }
    }

    /// 为一笔仍处于 `open` 的冻结登记实际渠道 `PricingBasis`（幂等，不覆盖已确认的结算金额）。
    ///
    /// # Errors
    ///
    /// 冻结不存在、已结束、令牌不匹配、`basis` 含非 `USD` 单价或超过 `i64::MAX` 时返回对应的
    /// `WalletError::Rejected`；数据库失败时返回 `WalletError::Storage`。
    pub async fn save_hold_basis(
        &self,
        account: &AccountId,
        request: &RequestId,
        hold: &HoldId,
        basis: &PricingBasis,
    ) -> Result<(), WalletError<PostgresError>> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let result = save_basis_in(&mut tx, account, request, hold, basis).await;
        finish(tx, result).await
    }

    /// 在调用 `Wallet::settle` 前原子持久化已确认的结算金额与 `PricingBasis`（与 24 小时自动释放互斥）。
    ///
    /// 若该冻结此前已记录了确认金额，保留已有记录并原样返回，避免覆盖已确认账单；若原本无金额，则原子写入并返回最新上下文。
    ///
    /// # Errors
    ///
    /// 冻结不存在、已结束、令牌不匹配、金额币种非 `USD` 或超过 `i64::MAX`、`basis` 不合法时返回对应的
    /// `WalletError::Rejected`；数据库失败时返回 `WalletError::Storage`。
    pub async fn record_hold_settlement(
        &self,
        account: &AccountId,
        request: &RequestId,
        hold: &HoldId,
        amount: Money,
        basis: &PricingBasis,
    ) -> Result<HoldSettlementContext, WalletError<PostgresError>> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let result = record_settlement_in(&mut tx, account, request, hold, amount, basis).await;
        finish(tx, result).await
    }
}

impl<C: Clock> PostgresWallet<C> {
    /// 在单事务内原子校验冻结仍未结束且不存在已确认结算金额后执行释放，防止与并发补结竞态误释。
    ///
    /// # Errors
    ///
    /// 冻结记录不存在或令牌不匹配时返回 `WalletError::Rejected`；存储或时钟异常时返回 `WalletError::Storage`。
    pub async fn release_if_unreadable(
        &self,
        account: &AccountId,
        request: &RequestId,
        hold: &HoldId,
    ) -> Result<ReleaseIfUnreadable, WalletError<PostgresError>> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let result =
            release_if_unreadable_in(&mut tx, self.clock.now(), account, request, hold).await;
        finish(tx, result).await
    }
}

async fn save_basis_in(
    tx: &mut Tx<'_>,
    account: &AccountId,
    request: &RequestId,
    hold: &HoldId,
    basis: &PricingBasis,
) -> Result<(), WalletError<PostgresError>> {
    validate_pricing_basis(basis).map_err(WalletError::Rejected)?;
    let Some((existing, stored)) = lock_hold(tx, account, request).await? else {
        return Err(reject_closed(None));
    };
    let _ = open_currency(&existing, &stored, hold)?;
    let exists = sqlx::query_scalar::<_, i64>(
        "SELECT basis_id FROM hold_settlement_contexts WHERE account = $1 AND request = $2 FOR UPDATE",
    )
    .bind(account.0.as_str())
    .bind(request.0.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(storage)?;
    if exists.is_some() {
        return Ok(());
    }
    let basis_id = insert_basis(tx, basis).await?;
    sqlx::query(
        "INSERT INTO hold_settlement_contexts (account, request, basis_id) VALUES ($1, $2, $3)",
    )
    .bind(account.0.as_str())
    .bind(request.0.as_str())
    .bind(basis_id)
    .execute(&mut **tx)
    .await
    .map_err(storage)?;
    Ok(())
}

pub(super) async fn record_settlement_in(
    tx: &mut Tx<'_>,
    account: &AccountId,
    request: &RequestId,
    hold: &HoldId,
    amount: Money,
    basis: &PricingBasis,
) -> Result<HoldSettlementContext, WalletError<PostgresError>> {
    if amount.currency != Currency::Usd {
        return Err(rejected(BillingRejection::CurrencyMismatch));
    }
    let amount_i64 =
        i64::try_from(amount.minor_units).map_err(|_| rejected(BillingRejection::Overflow))?;
    validate_pricing_basis(basis).map_err(WalletError::Rejected)?;
    let Some((existing, stored)) = lock_hold(tx, account, request).await? else {
        return Err(reject_closed(None));
    };
    let currency = open_currency(&existing, &stored, hold)?;
    if currency != amount.currency {
        return Err(rejected(BillingRejection::CurrencyMismatch));
    }
    let existing_ctx = lock_context(tx, account, request).await?;
    if let Some(ctx) = existing_ctx {
        if ctx.resolved_amount.is_some() {
            return Ok(ctx);
        }
        if ctx.basis == *basis {
            sqlx::query(
                "UPDATE hold_settlement_contexts SET resolved_currency = $3, resolved_amount = $4 \
                 WHERE account = $1 AND request = $2",
            )
            .bind(account.0.as_str())
            .bind(request.0.as_str())
            .bind(currency_code(amount.currency))
            .bind(amount_i64)
            .execute(&mut **tx)
            .await
            .map_err(storage)?;
        } else {
            let basis_id = insert_basis(tx, basis).await?;
            sqlx::query(
                "UPDATE hold_settlement_contexts SET basis_id = $3, resolved_currency = $4, resolved_amount = $5 \
                 WHERE account = $1 AND request = $2",
            )
            .bind(account.0.as_str())
            .bind(request.0.as_str())
            .bind(basis_id)
            .bind(currency_code(amount.currency))
            .bind(amount_i64)
            .execute(&mut **tx)
            .await
            .map_err(storage)?;
        }
        return Ok(HoldSettlementContext {
            basis: basis.clone(),
            resolved_amount: Some(amount),
        });
    }
    let basis_id = insert_basis(tx, basis).await?;
    sqlx::query(
        "INSERT INTO hold_settlement_contexts (account, request, basis_id, resolved_currency, resolved_amount) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(account.0.as_str())
    .bind(request.0.as_str())
    .bind(basis_id)
    .bind(currency_code(amount.currency))
    .bind(amount_i64)
    .execute(&mut **tx)
    .await
    .map_err(storage)?;
    Ok(HoldSettlementContext {
        basis: basis.clone(),
        resolved_amount: Some(amount),
    })
}

async fn release_if_unreadable_in(
    tx: &mut Tx<'_>,
    now: UnixMillis,
    account: &AccountId,
    request: &RequestId,
    hold: &HoldId,
) -> Result<ReleaseIfUnreadable, WalletError<PostgresError>> {
    let Some(key) = peek_key(tx, account, request).await? else {
        return Err(rejected(BillingRejection::HoldNotFound));
    };
    lock_key(tx, &key).await?;
    let Some((existing, stored)) = lock_hold(tx, account, request).await? else {
        return Err(rejected(BillingRejection::HoldNotFound));
    };
    if !matches!(existing, ExistingHold::Open(_)) {
        return Ok(ReleaseIfUnreadable::AlreadyFinalized);
    }
    let currency = open_currency(&existing, &stored, hold)?;
    let resolved = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT resolved_amount FROM hold_settlement_contexts \
         WHERE account = $1 AND request = $2 FOR UPDATE",
    )
    .bind(account.0.as_str())
    .bind(request.0.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(storage)?;
    if matches!(resolved, Some(Some(_))) {
        return Ok(ReleaseIfUnreadable::AlreadyResolved);
    }
    let Some(balance) = lock_balance(tx, account, currency).await? else {
        return Err(WalletError::Storage(PostgresError::MissingBalance));
    };
    let posted = from_domain(post_release(&ReleaseRequest {
        account,
        request,
        at: now,
        balance,
        existing: Some(existing),
    }))?;
    write_balance(tx, account, posted.balance).await?;
    set_hold_state(tx, account, request, "released").await?;
    insert_entries(tx, &posted.entries).await?;
    Ok(ReleaseIfUnreadable::Released)
}

async fn lock_context(
    tx: &mut Tx<'_>,
    account: &AccountId,
    request: &RequestId,
) -> Result<Option<HoldSettlementContext>, WalletError<PostgresError>> {
    let row = sqlx::query(LOCK_CONTEXT_SQL)
        .bind(account.0.as_str())
        .bind(request.0.as_str())
        .fetch_optional(&mut **tx)
        .await
        .map_err(storage)?;
    match row {
        None => Ok(None),
        Some(row) => Ok(Some(context_from_row(&row).map_err(WalletError::Storage)?)),
    }
}

fn context_from_row(row: &sqlx::postgres::PgRow) -> Result<HoldSettlementContext, PostgresError> {
    let basis = basis_from_row(row)?.ok_or(PostgresError::UnknownEntry)?;
    let resolved_currency: Option<String> = row.try_get("resolved_currency").map_err(database)?;
    let resolved_amount: Option<i64> = row.try_get("resolved_amount").map_err(database)?;
    let resolved_amount = match (resolved_currency, resolved_amount) {
        (None, None) => None,
        (Some(code), Some(minor)) => {
            let currency = parse_currency(&code)?;
            let minor_units = u64::try_from(minor).map_err(|_| PostgresError::AmountOutOfRange)?;
            Some(money(currency, minor_units))
        }
        _ => return Err(PostgresError::UnknownEntry),
    };
    Ok(HoldSettlementContext {
        basis,
        resolved_amount,
    })
}
