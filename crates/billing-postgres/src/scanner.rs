use std::fmt::Debug;
use std::future::Future;
use std::time::Duration;

use billing::errors::{BillingRejection, WalletError};
use billing::model::{PendingHold, PricingBasis};
use billing::ports::Wallet;
use kernel::model::{Currency, Money, UnixMillis};
use kernel::ports::Clock;

use crate::{PostgresError, PostgresWallet, ReleaseIfUnreadable};

/// 默认定时扫描间隔：每 10 分钟扫描一次未结束冻结。
pub const DEFAULT_SCAN_INTERVAL: Duration = Duration::from_secs(600);

/// 创建超过 1 小时且读得到用量时执行补结（单位：毫秒）。
pub const SETTLE_AGE_MILLIS: u64 = 3_600_000;

/// 创建超过 24 小时且仍读不到用量时自动释放并告警（单位：毫秒）。
pub const EXPIRE_AGE_MILLIS: u64 = 86_400_000;

/// 外部用量查询为挂起冻结恢复出的结算金额与计价依据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHoldUsage {
    /// 依据实际用量与 `basis` 计算出的结算金额。
    pub amount: Money,
    /// 请求挂起时选定的实际渠道计价依据。
    pub basis: PricingBasis,
}

/// 扫描器在持久化上下文尚无确认金额时用于查询上游或对账源的扩展接口。
pub trait HoldUsageLookup: Send + Sync {
    /// 查询失败时的错误类型。
    type Error: Debug + Send;

    /// 查询一笔未结束冻结是否已可读出实际用量；读不到时返回 `Ok(None)`。
    fn lookup(
        &self,
        pending: &PendingHold,
        basis: Option<&PricingBasis>,
    ) -> impl Future<Output = Result<Option<ResolvedHoldUsage>, Self::Error>> + Send;
}

/// 不查询外部数据源的默认实现，仅依据 `hold_settlement_contexts` 持久化记录扫描。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoExternalUsageLookup;

impl HoldUsageLookup for NoExternalUsageLookup {
    type Error = core::convert::Infallible;

    async fn lookup(
        &self,
        _pending: &PendingHold,
        _basis: Option<&PricingBasis>,
    ) -> Result<Option<ResolvedHoldUsage>, Self::Error> {
        Ok(None)
    }
}

/// 单轮扫描产生的告警事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanAlert {
    /// 补结会超出允许的负余额下限，冻结保持未结束待充值后补结（超过 24 小时也不自动释放）。
    SettleOverdraftExceeded {
        /// 受影响的冻结。
        pending: PendingHold,
        /// 本次尝试补结的金额。
        amount: Money,
        /// 是否已创建超过 24 小时。
        overdue_24h: bool,
    },
    /// 补结因存储或数据异常失败，冻结保持未结束待人工或下轮重试（超过 24 小时也不自动释放）。
    SettleFailed {
        /// 受影响的冻结。
        pending: PendingHold,
        /// 本次尝试补结的金额。
        amount: Money,
        /// 错误摘要。
        detail: String,
        /// 是否已创建超过 24 小时。
        overdue_24h: bool,
    },
    /// 外部用量查询出错；本次不释放冻结，留待下轮重试。
    LookupFailed {
        /// 受影响的冻结。
        pending: PendingHold,
        /// 错误摘要。
        detail: String,
    },
    /// 创建超过 24 小时且确认仍读不到用量，已原子释放冻结并告警。
    ExpiredReleased {
        /// 已释放的冻结。
        pending: PendingHold,
        /// 释放时刻。
        released_at: UnixMillis,
    },
    /// 超期释放执行失败，冻结仍保留待下轮重试。
    ReleaseFailed {
        /// 受影响的冻结。
        pending: PendingHold,
        /// 错误摘要。
        detail: String,
    },
}

/// 单轮未结束冻结扫描的统计与告警汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    /// 本轮命中的创建超过 1 小时的未结束冻结总数。
    pub scanned: usize,
    /// 本轮成功补结的笔数。
    pub settled: usize,
    /// 已核实真实用量为 0 且无扣费释放的笔数（不发过期告警）。
    pub released_zero_usage: usize,
    /// 创建超过 24 小时仍读不到用量而自动释放的笔数。
    pub released_expired: usize,
    /// 本轮保持挂起、未动钱或等待充值重试的笔数。
    pub kept_pending: usize,
    /// 并发已被其他路径结算或释放的笔数。
    pub already_finalized: usize,
    /// 本轮产生的告警列表。
    pub alerts: Vec<ScanAlert>,
}

/// 未结束冻结定时扫描器：每 10 分钟扫描一次，1 小时可读补结，24 小时读不到释放并告警。
pub struct HoldScanner<'a, C, L = NoExternalUsageLookup> {
    wallet: &'a PostgresWallet<C>,
    lookup: L,
}

impl<'a, C> HoldScanner<'a, C, NoExternalUsageLookup> {
    /// 使用仅依赖数据库持久化上下文的默认查询器构造扫描器。
    #[must_use]
    pub const fn new(wallet: &'a PostgresWallet<C>) -> Self {
        Self {
            wallet,
            lookup: NoExternalUsageLookup,
        }
    }
}

impl<'a, C, L> HoldScanner<'a, C, L> {
    /// 使用自定义外部用量查询器构造扫描器。
    #[must_use]
    pub const fn with_lookup(wallet: &'a PostgresWallet<C>, lookup: L) -> Self {
        Self { wallet, lookup }
    }
}

impl<C: Clock, L: HoldUsageLookup> HoldScanner<'_, C, L> {
    /// 以 `now` 为当前时刻执行一轮扫描：
    /// - 创建未超过 1 小时（`age <= 1h`）：跳过；
    /// - 创建超过 1 小时（`age > 1h`）：先查用量（持久化上下文优先，其次外部查询），读得到用量即持久化并补结（即使已超过 24 小时也不自动释放）；
    /// - 创建超过 1 小时但未超过 24 小时且读不到用量：保持挂起、不动钱；
    /// - 创建超过 24 小时且仍读不到用量：原子校验无已确认金额后释放并发 `ScanAlert::ExpiredReleased`。
    ///
    /// # Errors
    ///
    /// 无法列出未结束冻结或查询持久化上下文时返回 [`PostgresError`]。
    pub async fn scan_once(&self, now: UnixMillis) -> Result<ScanReport, PostgresError> {
        let cutoff = UnixMillis(now.0.saturating_sub(SETTLE_AGE_MILLIS));
        let holds = self
            .wallet
            .open_holds_created_before(cutoff)
            .await
            .map_err(wallet_to_postgres)?;
        let mut report = ScanReport {
            scanned: holds.len(),
            ..ScanReport::default()
        };
        for pending in holds {
            self.process_hold(now, pending, &mut report).await?;
        }
        Ok(report)
    }

    async fn process_hold(
        &self,
        now: UnixMillis,
        pending: PendingHold,
        report: &mut ScanReport,
    ) -> Result<(), PostgresError> {
        let age = now.0.saturating_sub(pending.created_at.0);
        let overdue_24h = age > EXPIRE_AGE_MILLIS;
        let context = self
            .wallet
            .hold_settlement_context(&pending.account, &pending.request)
            .await?;
        let settled_target = match context {
            Some(ctx) if ctx.resolved_amount.is_some() => {
                ctx.resolved_amount.map(|amount| (amount, ctx.basis))
            }
            maybe_ctx => {
                let basis_ref = maybe_ctx.as_ref().map(|ctx| &ctx.basis);
                match self.lookup.lookup(&pending, basis_ref).await {
                    Err(error) => {
                        report.kept_pending += 1;
                        report.alerts.push(ScanAlert::LookupFailed {
                            pending,
                            detail: format!("{error:?}"),
                        });
                        return Ok(());
                    }
                    Ok(None) => None,
                    Ok(Some(resolved)) => {
                        if resolved.amount.minor_units == 0
                            && resolved.amount.currency == Currency::Usd
                        {
                            self.release_zero_usage(pending, report).await;
                            return Ok(());
                        }
                        match self
                            .wallet
                            .record_hold_settlement(
                                &pending.account,
                                &pending.request,
                                &pending.hold,
                                resolved.amount,
                                &resolved.basis,
                            )
                            .await
                        {
                            Ok(committed) => committed
                                .resolved_amount
                                .map(|amount| (amount, committed.basis)),
                            Err(WalletError::Rejected(
                                BillingRejection::AlreadySettled
                                | BillingRejection::AlreadyReleased,
                            )) => {
                                report.already_finalized += 1;
                                return Ok(());
                            }
                            Err(error) => {
                                report.kept_pending += 1;
                                report.alerts.push(ScanAlert::SettleFailed {
                                    pending,
                                    amount: resolved.amount,
                                    detail: format!("{error:?}"),
                                    overdue_24h,
                                });
                                return Ok(());
                            }
                        }
                    }
                }
            }
        };

        if let Some((amount, basis)) = settled_target {
            self.settle_known(pending, amount, &basis, overdue_24h, report)
                .await;
            return Ok(());
        }

        if overdue_24h {
            self.release_expired(now, pending, report).await;
        } else {
            report.kept_pending += 1;
        }
        Ok(())
    }

    async fn settle_known(
        &self,
        pending: PendingHold,
        amount: Money,
        basis: &PricingBasis,
        overdue_24h: bool,
        report: &mut ScanReport,
    ) {
        match self
            .wallet
            .settle(&pending.account, &pending.request, &pending.hold, amount, basis)
            .await
        {
            Ok(()) => {
                report.settled += 1;
            }
            Err(WalletError::Rejected(
                BillingRejection::AlreadySettled | BillingRejection::AlreadyReleased,
            )) => {
                report.already_finalized += 1;
            }
            Err(WalletError::Rejected(BillingRejection::OverdraftLimitExceeded)) => {
                report.kept_pending += 1;
                report.alerts.push(ScanAlert::SettleOverdraftExceeded {
                    pending,
                    amount,
                    overdue_24h,
                });
            }
            Err(error) => {
                report.kept_pending += 1;
                report.alerts.push(ScanAlert::SettleFailed {
                    pending,
                    amount,
                    detail: format!("{error:?}"),
                    overdue_24h,
                });
            }
        }
    }

    async fn release_zero_usage(&self, pending: PendingHold, report: &mut ScanReport) {
        match self
            .wallet
            .release_if_unreadable(&pending.account, &pending.request, &pending.hold)
            .await
        {
            Ok(ReleaseIfUnreadable::Released) => {
                report.released_zero_usage += 1;
            }
            Ok(ReleaseIfUnreadable::AlreadyFinalized) => {
                report.already_finalized += 1;
            }
            Ok(ReleaseIfUnreadable::AlreadyResolved) => {
                report.kept_pending += 1;
            }
            Err(error) => {
                report.kept_pending += 1;
                report.alerts.push(ScanAlert::ReleaseFailed {
                    pending,
                    detail: format!("{error:?}"),
                });
            }
        }
    }

    async fn release_expired(
        &self,
        now: UnixMillis,
        pending: PendingHold,
        report: &mut ScanReport,
    ) {
        match self
            .wallet
            .release_if_unreadable(&pending.account, &pending.request, &pending.hold)
            .await
        {
            Ok(ReleaseIfUnreadable::Released) => {
                report.released_expired += 1;
                report.alerts.push(ScanAlert::ExpiredReleased {
                    pending,
                    released_at: now,
                });
            }
            Ok(ReleaseIfUnreadable::AlreadyFinalized) => {
                report.already_finalized += 1;
            }
            Ok(ReleaseIfUnreadable::AlreadyResolved) => {
                report.kept_pending += 1;
            }
            Err(error) => {
                report.kept_pending += 1;
                report.alerts.push(ScanAlert::ReleaseFailed {
                    pending,
                    detail: format!("{error:?}"),
                });
            }
        }
    }
}

const fn wallet_to_postgres(error: WalletError<PostgresError>) -> PostgresError {
    match error {
        WalletError::Storage(inner) => inner,
        WalletError::Rejected(_) => PostgresError::UnknownHold,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;

    use billing::model::{PendingHold, PricingBasis, DEFAULT_USD_OVERDRAFT_LIMIT};
    use billing::ports::{Funding, Wallet};
    use billing_memory::{sample_basis, ManualClock};
    use kernel::model::{
        AccountId, CreditId, Currency, KeyId, Money, RequestId, SignedMoney, UnixMillis,
    };

    use super::{
        HoldScanner, HoldUsageLookup, ResolvedHoldUsage, ScanAlert, DEFAULT_SCAN_INTERVAL,
        EXPIRE_AGE_MILLIS, SETTLE_AGE_MILLIS,
    };
    use crate::testdb::{database_url, schema_pool};
    use crate::{PostgresWallet, ReleaseIfUnreadable};

    fn runtime() -> tokio::runtime::Runtime {
        match tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => panic!("{error}"),
        }
    }

    fn block<T>(future: impl Future<Output = T>) -> T {
        runtime().block_on(future)
    }

    fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{error:?}"),
        }
    }

    fn usd(minor_units: u64) -> Money {
        Money {
            currency: Currency::Usd,
            minor_units,
        }
    }

    fn signed_usd(minor_units: i64) -> SignedMoney {
        SignedMoney {
            currency: Currency::Usd,
            minor_units,
        }
    }

    async fn open_wallet(now: u64) -> PostgresWallet<ManualClock> {
        let pool = schema_pool(&database_url()).await;
        ok(PostgresWallet::<ManualClock>::migrate(&pool).await);
        PostgresWallet::new(pool, ManualClock::new(UnixMillis(now)))
    }

    struct MapLookup {
        outcomes: BTreeMap<String, Result<Option<ResolvedHoldUsage>, &'static str>>,
    }

    impl HoldUsageLookup for MapLookup {
        type Error = &'static str;

        async fn lookup(
            &self,
            pending: &PendingHold,
            _basis: Option<&PricingBasis>,
        ) -> Result<Option<ResolvedHoldUsage>, Self::Error> {
            self.outcomes
                .get(&pending.request.0)
                .cloned()
                .unwrap_or(Ok(None))
        }
    }

    #[test]
    fn scanner_settles_readable_holds_past_one_hour_and_skips_exact_boundary() {
        block(async {
            assert_eq!(DEFAULT_SCAN_INTERVAL.as_secs(), 600);
            let wallet = open_wallet(1_000).await;
            let account = AccountId(String::from("scan-settle"));
            let key = KeyId(String::from("scan-key"));
            let req = RequestId(String::from("req-1h"));
            ok(wallet.open_account(&account, Currency::Usd).await);
            ok(wallet
                .credit(&account, &CreditId(String::from("c-1")), usd(100))
                .await);
            let hold_id = ok(wallet.hold(&account, &req, &key, None, usd(100)).await);
            ok(wallet
                .record_hold_settlement(&account, &req, &hold_id, usd(130), &sample_basis())
                .await);

            let scanner = HoldScanner::new(&wallet);
            let at_boundary = ok(scanner
                .scan_once(UnixMillis(1_000 + SETTLE_AGE_MILLIS))
                .await);
            assert_eq!(at_boundary.scanned, 0);
            assert_eq!(at_boundary.settled, 0);

            let after_one_hour = ok(scanner
                .scan_once(UnixMillis(1_000 + SETTLE_AGE_MILLIS + 1))
                .await);
            assert_eq!(after_one_hour.scanned, 1);
            assert_eq!(after_one_hour.settled, 1);
            assert!(after_one_hour.alerts.is_empty());
            assert_eq!(
                ok(wallet.balance(&account, Currency::Usd).await),
                signed_usd(-30)
            );
        });
    }

    #[test]
    fn scanner_keeps_overdrafted_settle_unfinished_past_24h_and_settles_after_credit() {
        block(async {
            let wallet = open_wallet(1_000).await;
            let account = AccountId(String::from("scan-overdraft"));
            let key = KeyId(String::from("scan-key"));
            let req = RequestId(String::from("req-od"));
            ok(wallet.open_account(&account, Currency::Usd).await);
            ok(wallet
                .credit(&account, &CreditId(String::from("c-1")), usd(100))
                .await);
            let hold_id = ok(wallet.hold(&account, &req, &key, None, usd(100)).await);
            let huge = usd(100 + DEFAULT_USD_OVERDRAFT_LIMIT + 5);
            ok(wallet
                .record_hold_settlement(&account, &req, &hold_id, huge, &sample_basis())
                .await);

            let scanner = HoldScanner::new(&wallet);
            let past_24h = ok(scanner
                .scan_once(UnixMillis(1_000 + EXPIRE_AGE_MILLIS + 10))
                .await);
            assert_eq!(past_24h.scanned, 1);
            assert_eq!(past_24h.settled, 0);
            assert_eq!(past_24h.released_expired, 0);
            assert_eq!(past_24h.kept_pending, 1);
            assert!(matches!(
                past_24h.alerts.as_slice(),
                [ScanAlert::SettleOverdraftExceeded {
                    amount,
                    overdue_24h: true,
                    ..
                }] if *amount == huge
            ));
            assert_eq!(ok(wallet.held(&account, &req).await), usd(100));

            ok(wallet
                .credit(&account, &CreditId(String::from("c-topup")), usd(5))
                .await);
            let retried = ok(scanner
                .scan_once(UnixMillis(1_000 + EXPIRE_AGE_MILLIS + 600_010))
                .await);
            assert_eq!(retried.settled, 1);
            assert!(retried.alerts.is_empty());
            assert_eq!(
                ok(wallet.balance(&account, Currency::Usd).await),
                signed_usd(-5_000_000_000)
            );
        });
    }

    #[test]
    fn scanner_keeps_unreadable_until_24h_then_releases_and_alerts() {
        block(async {
            let wallet = open_wallet(2_000).await;
            let account = AccountId(String::from("scan-expire"));
            let key = KeyId(String::from("scan-key"));
            let req = RequestId(String::from("req-unreadable"));
            ok(wallet.open_account(&account, Currency::Usd).await);
            ok(wallet
                .credit(&account, &CreditId(String::from("c-1")), usd(80))
                .await);
            let hold_id = ok(wallet.hold(&account, &req, &key, None, usd(50)).await);
            ok(wallet
                .save_hold_basis(&account, &req, &hold_id, &sample_basis())
                .await);

            let scanner = HoldScanner::new(&wallet);
            let mid = ok(scanner
                .scan_once(UnixMillis(2_000 + EXPIRE_AGE_MILLIS))
                .await);
            assert_eq!(mid.scanned, 1);
            assert_eq!(mid.kept_pending, 1);
            assert_eq!(mid.released_expired, 0);
            assert!(mid.alerts.is_empty());
            assert_eq!(
                ok(wallet.balance(&account, Currency::Usd).await),
                signed_usd(30)
            );

            let expired_at = UnixMillis(2_000 + EXPIRE_AGE_MILLIS + 1);
            let expired = ok(scanner.scan_once(expired_at).await);
            assert_eq!(expired.scanned, 1);
            assert_eq!(expired.released_expired, 1);
            assert!(matches!(
                expired.alerts.as_slice(),
                [ScanAlert::ExpiredReleased { released_at, .. }] if *released_at == expired_at
            ));
            assert_eq!(
                ok(wallet.balance(&account, Currency::Usd).await),
                signed_usd(80)
            );
        });
    }

    #[test]
    fn scanner_checks_external_lookup_before_24h_release_and_never_releases_on_lookup_error() {
        block(async {
            let wallet = open_wallet(3_000).await;
            let account = AccountId(String::from("scan-lookup"));
            let key = KeyId(String::from("scan-key"));
            let req_recovered = RequestId(String::from("req-recovered"));
            let req_zero = RequestId(String::from("req-zero"));
            let req_err = RequestId(String::from("req-err"));
            ok(wallet.open_account(&account, Currency::Usd).await);
            ok(wallet
                .credit(&account, &CreditId(String::from("c-1")), usd(300))
                .await);
            let h1 = ok(wallet.hold(&account, &req_recovered, &key, None, usd(50)).await);
            let h2 = ok(wallet.hold(&account, &req_zero, &key, None, usd(40)).await);
            let h3 = ok(wallet.hold(&account, &req_err, &key, None, usd(30)).await);
            ok(wallet
                .save_hold_basis(&account, &req_recovered, &h1, &sample_basis())
                .await);
            ok(wallet
                .save_hold_basis(&account, &req_zero, &h2, &sample_basis())
                .await);
            ok(wallet
                .save_hold_basis(&account, &req_err, &h3, &sample_basis())
                .await);

            let mut outcomes = BTreeMap::new();
            outcomes.insert(
                String::from("req-recovered"),
                Ok(Some(ResolvedHoldUsage {
                    amount: usd(70),
                    basis: sample_basis(),
                })),
            );
            outcomes.insert(
                String::from("req-zero"),
                Ok(Some(ResolvedHoldUsage {
                    amount: usd(0),
                    basis: sample_basis(),
                })),
            );
            outcomes.insert(String::from("req-err"), Err("upstream timeout"));
            let scanner = HoldScanner::with_lookup(&wallet, MapLookup { outcomes });
            let report = ok(scanner
                .scan_once(UnixMillis(3_000 + EXPIRE_AGE_MILLIS + 50))
                .await);
            assert_eq!(report.scanned, 3);
            assert_eq!(report.settled, 1);
            assert_eq!(report.released_zero_usage, 1);
            assert_eq!(report.released_expired, 0);
            assert_eq!(report.kept_pending, 1);
            assert!(matches!(
                report.alerts.as_slice(),
                [ScanAlert::LookupFailed { .. }]
            ));
            assert_eq!(
                ok(wallet.balance(&account, Currency::Usd).await),
                signed_usd(200)
            );
            assert_eq!(ok(wallet.held(&account, &req_err).await), usd(30));
        });
    }

    #[test]
    fn release_if_unreadable_refuses_when_amount_was_recorded_or_hold_already_closed() {
        block(async {
            let wallet = open_wallet(4_000).await;
            let account = AccountId(String::from("scan-race"));
            let key = KeyId(String::from("scan-key"));
            let req_resolved = RequestId(String::from("req-resolved"));
            let req_closed = RequestId(String::from("req-closed"));
            ok(wallet.open_account(&account, Currency::Usd).await);
            ok(wallet
                .credit(&account, &CreditId(String::from("c-1")), usd(200))
                .await);
            let h1 = ok(wallet.hold(&account, &req_resolved, &key, None, usd(50)).await);
            let h2 = ok(wallet.hold(&account, &req_closed, &key, None, usd(50)).await);
            ok(wallet
                .record_hold_settlement(&account, &req_resolved, &h1, usd(60), &sample_basis())
                .await);
            assert_eq!(
                ok(wallet.release_if_unreadable(&account, &req_resolved, &h1).await),
                ReleaseIfUnreadable::AlreadyResolved
            );
            ok(wallet
                .settle(&account, &req_closed, &h2, usd(50), &sample_basis())
                .await);
            assert_eq!(
                ok(wallet.release_if_unreadable(&account, &req_closed, &h2).await),
                ReleaseIfUnreadable::AlreadyFinalized
            );
        });
    }
}
