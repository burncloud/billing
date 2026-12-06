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

/// 单轮扫描产生的告警事件：`SettleOverdraftExceeded` 补结触达透支下限，`SettleFailed` 补结失败，
/// `LookupFailed` 外部/上下文查询失败，`ExpiredReleased` 超 24 小时读不到用量已释放，`ReleaseFailed` 释放失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanAlert {
    SettleOverdraftExceeded {
        pending: PendingHold,
        amount: Money,
        overdue_24h: bool,
    },
    SettleFailed {
        pending: PendingHold,
        amount: Money,
        detail: String,
        overdue_24h: bool,
    },
    LookupFailed {
        pending: PendingHold,
        detail: String,
    },
    ExpiredReleased {
        pending: PendingHold,
        released_at: UnixMillis,
    },
    ReleaseFailed {
        pending: PendingHold,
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

impl<C: Clock + Send + Sync, L: HoldUsageLookup> HoldScanner<'_, C, L> {
    /// 以 `now` 为当前时刻执行一轮扫描：
    /// - 创建未超过 1 小时（`age <= 1h`）：跳过；
    /// - 创建超过 1 小时（`age > 1h`）：先查用量（持久化上下文优先，其次外部查询），读得到用量即持久化并补结（即使已超过 24 小时也不自动释放）；
    /// - 创建超过 1 小时但未超过 24 小时且读不到用量：保持挂起、不动钱；
    /// - 创建超过 24 小时且仍读不到用量：原子校验无已确认金额后释放并发 `ScanAlert::ExpiredReleased`。
    ///
    /// 单笔冻结查询或处理失败不会中止整轮扫描，避免丢失同轮已提交释放的告警。
    ///
    /// # Errors
    ///
    /// 无法列出未结束冻结时返回 [`PostgresError`]。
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
            self.process_hold(now, pending, &mut report).await;
        }
        Ok(report)
    }

    async fn process_hold(&self, now: UnixMillis, pending: PendingHold, report: &mut ScanReport) {
        let age = now.0.saturating_sub(pending.created_at.0);
        let overdue_24h = age > EXPIRE_AGE_MILLIS;
        let context = match self
            .wallet
            .hold_settlement_context(&pending.account, &pending.request)
            .await
        {
            Ok(context) => context,
            Err(error) => {
                report.kept_pending += 1;
                report.alerts.push(ScanAlert::LookupFailed {
                    pending,
                    detail: format!("{error:?}"),
                });
                return;
            }
        };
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
                        return;
                    }
                    Ok(None) => None,
                    Ok(Some(resolved)) => {
                        if resolved.amount.minor_units == 0
                            && resolved.amount.currency == Currency::Usd
                        {
                            self.release_zero_usage(pending, report).await;
                            return;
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
                                return;
                            }
                            Err(error) => {
                                report.kept_pending += 1;
                                report.alerts.push(ScanAlert::SettleFailed {
                                    pending,
                                    amount: resolved.amount,
                                    detail: format!("{error:?}"),
                                    overdue_24h,
                                });
                                return;
                            }
                        }
                    }
                }
            }
        };

        if let Some((amount, basis)) = settled_target {
            self.settle_known(pending, amount, &basis, overdue_24h, report)
                .await;
            return;
        }

        if overdue_24h {
            self.release_expired(now, pending, report).await;
        } else {
            report.kept_pending += 1;
        }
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
            .settle(
                &pending.account,
                &pending.request,
                &pending.hold,
                amount,
                basis,
            )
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

fn wallet_to_postgres(error: WalletError<PostgresError>) -> PostgresError {
    match error {
        WalletError::Storage(inner) => inner,
        WalletError::Rejected(_) => PostgresError::UnknownHold,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;

    use billing::errors::{BillingRejection, WalletError};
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

    fn block<T>(future: impl Future<Output = T>) -> T {
        let runtime = ok(tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build());
        runtime.block_on(future)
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

    async fn funded_wallet(
        now: u64,
        account: &str,
        credit: u64,
    ) -> (PostgresWallet<ManualClock>, AccountId, KeyId) {
        let pool = schema_pool(&database_url()).await;
        ok(PostgresWallet::<ManualClock>::migrate(&pool).await);
        let wallet = PostgresWallet::new(pool, ManualClock::new(UnixMillis(now)));
        let account = AccountId(String::from(account));
        ok(wallet.open_account(&account, Currency::Usd).await);
        ok(wallet
            .credit(&account, &CreditId(String::from("c-1")), usd(credit))
            .await);
        (wallet, account, KeyId(String::from("scan-key")))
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
            let (wallet, account, key) = funded_wallet(1_000, "scan-settle", 100).await;
            let req = RequestId(String::from("req-1h"));
            let hold_id = ok(wallet.hold(&account, &req, &key, None, usd(100)).await);
            ok(wallet
                .record_hold_settlement(&account, &req, &hold_id, usd(130), &sample_basis())
                .await);

            let scanner = HoldScanner::new(&wallet);
            let at_boundary = ok(scanner
                .scan_once(UnixMillis(1_000 + SETTLE_AGE_MILLIS))
                .await);
            assert_eq!((at_boundary.scanned, at_boundary.settled), (0, 0));

            let after = ok(scanner
                .scan_once(UnixMillis(1_000 + SETTLE_AGE_MILLIS + 1))
                .await);
            assert_eq!((after.scanned, after.settled), (1, 1));
            assert!(after.alerts.is_empty());
            assert_eq!(
                ok(wallet.balance(&account, Currency::Usd).await),
                signed_usd(-30)
            );
        });
    }

    #[test]
    fn scanner_keeps_overdrafted_settle_unfinished_past_24h_and_settles_after_credit() {
        block(async {
            let (wallet, account, key) = funded_wallet(1_000, "scan-overdraft", 100).await;
            let req = RequestId(String::from("req-od"));
            let hold_id = ok(wallet.hold(&account, &req, &key, None, usd(100)).await);
            let huge = usd(100 + DEFAULT_USD_OVERDRAFT_LIMIT + 5);
            assert!(matches!(
                wallet
                    .settle(&account, &req, &hold_id, huge, &sample_basis())
                    .await,
                Err(WalletError::Rejected(
                    BillingRejection::OverdraftLimitExceeded
                ))
            ));

            let scanner = HoldScanner::new(&wallet);
            let past = ok(scanner
                .scan_once(UnixMillis(1_000 + EXPIRE_AGE_MILLIS + 10))
                .await);
            assert_eq!(
                (
                    past.scanned,
                    past.settled,
                    past.released_expired,
                    past.kept_pending
                ),
                (1, 0, 0, 1)
            );
            assert!(matches!(
                past.alerts.as_slice(),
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
            let (wallet, account, key) = funded_wallet(2_000, "scan-expire", 80).await;
            let req = RequestId(String::from("req-unreadable"));
            let hold_id = ok(wallet.hold(&account, &req, &key, None, usd(50)).await);
            ok(wallet
                .save_hold_basis(&account, &req, &hold_id, &sample_basis())
                .await);

            let scanner = HoldScanner::new(&wallet);
            let mid = ok(scanner
                .scan_once(UnixMillis(2_000 + EXPIRE_AGE_MILLIS))
                .await);
            assert_eq!(
                (mid.scanned, mid.kept_pending, mid.released_expired),
                (1, 1, 0)
            );
            assert!(mid.alerts.is_empty());
            assert_eq!(
                ok(wallet.balance(&account, Currency::Usd).await),
                signed_usd(30)
            );

            let expired_at = UnixMillis(2_000 + EXPIRE_AGE_MILLIS + 1);
            let expired = ok(scanner.scan_once(expired_at).await);
            assert_eq!((expired.scanned, expired.released_expired), (1, 1));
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
            let (wallet, account, key) = funded_wallet(3_000, "scan-lookup", 300).await;
            let r1 = RequestId(String::from("req-recovered"));
            let r2 = RequestId(String::from("req-zero"));
            let r3 = RequestId(String::from("req-err"));
            let h1 = ok(wallet.hold(&account, &r1, &key, None, usd(50)).await);
            let h2 = ok(wallet.hold(&account, &r2, &key, None, usd(40)).await);
            let h3 = ok(wallet.hold(&account, &r3, &key, None, usd(30)).await);
            ok(wallet
                .save_hold_basis(&account, &r1, &h1, &sample_basis())
                .await);
            ok(wallet
                .save_hold_basis(&account, &r2, &h2, &sample_basis())
                .await);
            ok(wallet
                .save_hold_basis(&account, &r3, &h3, &sample_basis())
                .await);

            let resolved = |minor| ResolvedHoldUsage {
                amount: usd(minor),
                basis: sample_basis(),
            };
            let outcomes = BTreeMap::from([
                (String::from("req-recovered"), Ok(Some(resolved(70)))),
                (String::from("req-zero"), Ok(Some(resolved(0)))),
                (String::from("req-err"), Err("upstream timeout")),
            ]);
            let scanner = HoldScanner::with_lookup(&wallet, MapLookup { outcomes });
            let report = ok(scanner
                .scan_once(UnixMillis(3_000 + EXPIRE_AGE_MILLIS + 50))
                .await);
            assert_eq!(
                (
                    report.scanned,
                    report.settled,
                    report.released_zero_usage,
                    report.released_expired,
                    report.kept_pending,
                ),
                (3, 1, 1, 0, 1)
            );
            assert!(matches!(
                report.alerts.as_slice(),
                [ScanAlert::LookupFailed { .. }]
            ));
            assert_eq!(
                ok(wallet.balance(&account, Currency::Usd).await),
                signed_usd(200)
            );
            assert_eq!(ok(wallet.held(&account, &r3).await), usd(30));
        });
    }

    #[test]
    fn release_if_unreadable_refuses_when_amount_was_recorded_or_hold_already_closed() {
        block(async {
            let (wallet, account, key) = funded_wallet(4_000, "scan-race", 200).await;
            let r1 = RequestId(String::from("req-resolved"));
            let r2 = RequestId(String::from("req-closed"));
            let h1 = ok(wallet.hold(&account, &r1, &key, None, usd(50)).await);
            let h2 = ok(wallet.hold(&account, &r2, &key, None, usd(50)).await);
            ok(wallet
                .record_hold_settlement(&account, &r1, &h1, usd(60), &sample_basis())
                .await);
            assert_eq!(
                ok(wallet.release_if_unreadable(&account, &r1, &h1).await),
                ReleaseIfUnreadable::AlreadyResolved
            );
            ok(wallet
                .settle(&account, &r2, &h2, usd(50), &sample_basis())
                .await);
            assert_eq!(
                ok(wallet.release_if_unreadable(&account, &r2, &h2).await),
                ReleaseIfUnreadable::AlreadyFinalized
            );
        });
    }
}
