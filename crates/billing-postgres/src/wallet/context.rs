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
const TRY_SCAN_LOCK_SQL: &str = "SELECT k, pg_try_advisory_lock(k) FROM (SELECT hashtextextended(current_schema() || ':' || $1, 7919) AS k) s";

pub(crate) struct HoldScanGuard {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    key: i64,
}
impl Drop for HoldScanGuard {
    fn drop(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            conn.close_on_drop();
        }
    }
}
impl HoldScanGuard {
    pub(crate) async fn unlock(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let ok = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
                .bind(self.key)
                .fetch_one(&mut *conn)
                .await;
            if !matches!(ok, Ok(true)) {
                conn.close_on_drop();
            }
        }
    }
}
impl<C> PostgresWallet<C> {
    pub(crate) async fn try_lock_hold_scan(
        &self,
        account: &AccountId,
        request: &RequestId,
    ) -> Result<Option<HoldScanGuard>, PostgresError> {
        let mut conn = self.pool.acquire().await.map_err(database)?;
        let (ac, rq) = (account.0.as_str(), request.0.as_str());
        let tag = format!("{}:{ac}:{}:{rq}", ac.len(), rq.len());
        let (key, acquired): (i64, bool) = match sqlx::query_as(TRY_SCAN_LOCK_SQL)
            .bind(tag.as_str())
            .fetch_one(&mut *conn)
            .await
        {
            Ok(row) => row,
            Err(error) => {
                conn.close_on_drop();
                return Err(database(error));
            }
        };
        Ok(acquired.then_some(HoldScanGuard {
            conn: Some(conn),
            key,
        }))
    }
    /// 读取一笔冻结的持久化结算上下文（若未登记返回 `Ok(None)`）。
    ///
    /// # Errors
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
        row.as_ref().map(context_from_row).transpose()
    }
    /// 为一笔仍处于 `open` 的冻结登记实际渠道 `PricingBasis`（幂等，不覆盖已确认的结算金额）。
    ///
    /// # Errors
    /// 冻结不存在、已结束、令牌不匹配或 `basis` 非法时返回 `WalletError::Rejected`；数据库失败时返回 `WalletError::Storage`。
    pub async fn save_hold_basis(
        &self,
        account: &AccountId,
        request: &RequestId,
        hold: &HoldId,
        basis: &PricingBasis,
    ) -> Result<(), WalletError<PostgresError>> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let res = save_basis_in(&mut tx, account, request, hold, basis).await;
        finish(tx, res).await
    }
    /// 在调用 `Wallet::settle` 前原子持久化已确认的结算金额与 `PricingBasis`（与 24 小时自动释放互斥）；已有确认金额时保留原值并返回。
    ///
    /// # Errors
    /// 冻结不存在、已结束、令牌不匹配、金额或 `basis` 非法时返回 `WalletError::Rejected`；数据库失败时返回 `WalletError::Storage`。
    pub async fn record_hold_settlement(
        &self,
        account: &AccountId,
        request: &RequestId,
        hold: &HoldId,
        amount: Money,
        basis: &PricingBasis,
    ) -> Result<HoldSettlementContext, WalletError<PostgresError>> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let res = record_settlement_in(&mut tx, account, request, hold, amount, basis).await;
        finish(tx, res).await
    }
}
impl<C: Clock> PostgresWallet<C> {
    /// 在单事务内原子校验冻结仍未结束且不存在已确认结算金额后执行释放，防止与并发补结竞态误释。
    ///
    /// # Errors
    /// 冻结不存在或令牌不匹配时返回 `WalletError::Rejected`；存储或时钟异常时返回 `WalletError::Storage`。
    pub async fn release_if_unreadable(
        &self,
        account: &AccountId,
        request: &RequestId,
        hold: &HoldId,
    ) -> Result<ReleaseIfUnreadable, WalletError<PostgresError>> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let res = release_if_unreadable_in(&mut tx, self.clock.now(), account, request, hold).await;
        finish(tx, res).await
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
    let (ac, rq) = (account.0.as_str(), request.0.as_str());
    let exists = sqlx::query_scalar::<_, i64>(
        "SELECT basis_id FROM hold_settlement_contexts WHERE account = $1 AND request = $2 FOR UPDATE",
    )
    .bind(ac)
    .bind(rq)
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
    .bind(ac)
    .bind(rq)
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
    let minor =
        i64::try_from(amount.minor_units).map_err(|_| rejected(BillingRejection::Overflow))?;
    validate_pricing_basis(basis).map_err(WalletError::Rejected)?;
    let Some((existing, stored)) = lock_hold(tx, account, request).await? else {
        return Err(reject_closed(None));
    };
    if open_currency(&existing, &stored, hold)? != amount.currency {
        return Err(rejected(BillingRejection::CurrencyMismatch));
    }
    let (ac, rq) = (account.0.as_str(), request.0.as_str());
    let cc = currency_code(amount.currency);
    if let Some(ctx) = lock_context(tx, account, request).await? {
        if ctx.resolved_amount.is_some() {
            return Ok(ctx);
        }
        let sql = if ctx.basis == *basis {
            "UPDATE hold_settlement_contexts SET resolved_currency = $3, resolved_amount = $4 WHERE account = $1 AND request = $2"
        } else {
            "UPDATE hold_settlement_contexts SET resolved_currency = $3, resolved_amount = $4, basis_id = $5 WHERE account = $1 AND request = $2"
        };
        let mut query = sqlx::query(sql)
            .bind(ac)
            .bind(rq)
            .bind(cc)
            .bind(minor);
        if ctx.basis != *basis {
            query = query.bind(insert_basis(tx, basis).await?);
        }
        query.execute(&mut **tx).await.map_err(storage)?;
    } else {
        let basis_id = insert_basis(tx, basis).await?;
        sqlx::query(
            "INSERT INTO hold_settlement_contexts (account, request, basis_id, resolved_currency, resolved_amount) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(ac)
        .bind(rq)
        .bind(basis_id)
        .bind(cc)
        .bind(minor)
        .execute(&mut **tx)
        .await
        .map_err(storage)?;
    }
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
    if lock_context(tx, account, request)
        .await?
        .is_some_and(|ctx| ctx.resolved_amount.is_some())
    {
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
pub(super) async fn lock_context(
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
    row.as_ref()
        .map(context_from_row)
        .transpose()
        .map_err(WalletError::Storage)
}
fn context_from_row(row: &sqlx::postgres::PgRow) -> Result<HoldSettlementContext, PostgresError> {
    let basis = basis_from_row(row)?.ok_or(PostgresError::UnknownEntry)?;
    let code: Option<String> = row.try_get("resolved_currency").map_err(database)?;
    let minor: Option<i64> = row.try_get("resolved_amount").map_err(database)?;
    let resolved_amount = match (code, minor) {
        (None, None) => None,
        (Some(code), Some(minor)) => {
            let minor_units = u64::try_from(minor).map_err(|_| PostgresError::AmountOutOfRange)?;
            Some(money(parse_currency(&code)?, minor_units))
        }
        _ => return Err(PostgresError::UnknownEntry),
    };
    Ok(HoldSettlementContext {
        basis,
        resolved_amount,
    })
}
