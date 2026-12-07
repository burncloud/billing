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
    fn lookup(
        &self,
        _pending: &PendingHold,
        _basis: Option<&PricingBasis>,
    ) -> impl Future<Output = Result<Option<ResolvedHoldUsage>, Self::Error>> + Send {
        std::future::ready(Ok(None))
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
fn push_lookup_err(report: &mut ScanReport, pending: PendingHold, error: impl Debug) {
    report.kept_pending += 1;
    report.alerts.push(ScanAlert::LookupFailed {
        pending,
        detail: format!("{error:?}"),
    });
}
fn push_settle_err(
    report: &mut ScanReport,
    pending: PendingHold,
    amount: Money,
    overdue_24h: bool,
    error: impl Debug,
) {
    report.kept_pending += 1;
    report.alerts.push(ScanAlert::SettleFailed {
        pending,
        amount,
        detail: format!("{error:?}"),
        overdue_24h,
    });
}
enum LookupStep {
    Settle(Money, PricingBasis),
    Unreadable,
    Done,
}
impl<C: Clock + Send + Sync, L: HoldUsageLookup> HoldScanner<'_, C, L> {
    /// 以 `now` 为当前时刻执行一轮扫描：
    /// - 创建未超过 1 小时（`age <= 1h`）：跳过；
    /// - 创建超过 1 小时（`age > 1h`）：先查用量（持久化上下文优先，其次外部查询），读得到用量即持久化并补结（即使已超过 24 小时也不自动释放）；
    /// - 创建超过 1 小时但未超过 24 小时且读不到用量：保持挂起、不动钱；
    /// - 创建超过 24 小时且仍读不到用量：原子校验无已确认金额后释放并发 `ScanAlert::ExpiredReleased`。
    ///
    /// 单笔冻结查询或处理失败不会中止整轮扫描；每笔并发扫描占用 1 条会话锁连接，连接池至少需配置 2 条连接。
    ///
    /// # Errors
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
        let guard = match self
            .wallet
            .try_lock_hold_scan(&pending.account, &pending.request)
            .await
        {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                report.kept_pending += 1;
                return;
            }
            Err(error) => {
                push_lookup_err(report, pending, error);
                return;
            }
        };
        self.process_locked_hold(now, pending, report).await;
        guard.unlock().await;
    }
    async fn process_locked_hold(
        &self,
        now: UnixMillis,
        pending: PendingHold,
        report: &mut ScanReport,
    ) {
        let overdue_24h = now.0.saturating_sub(pending.created_at.0) > EXPIRE_AGE_MILLIS;
        match self.resolve_step(&pending, overdue_24h, report).await {
            LookupStep::Done => {}
            LookupStep::Settle(amount, basis) => {
                self.settle_known(pending, amount, &basis, overdue_24h, report)
                    .await;
            }
            LookupStep::Unreadable if overdue_24h => {
                self.release_unreadable(pending, Some(now), report).await;
            }
            LookupStep::Unreadable => report.kept_pending += 1,
        }
    }
    async fn resolve_step(
        &self,
        pending: &PendingHold,
        overdue_24h: bool,
        report: &mut ScanReport,
    ) -> LookupStep {
        let ctx = match self
            .wallet
            .hold_settlement_context(&pending.account, &pending.request)
            .await
        {
            Ok(ctx) => ctx,
            Err(err) => {
                push_lookup_err(report, pending.clone(), err);
                return LookupStep::Done;
            }
        };
        if let Some(c) = &ctx {
            if let Some(amount) = c.resolved_amount {
                return LookupStep::Settle(amount, c.basis.clone());
            }
        }
        let basis_ref = ctx.as_ref().map(|c| &c.basis);
        let resolved = match self.lookup.lookup(pending, basis_ref).await {
            Ok(Some(res)) => res,
            Ok(None) => return LookupStep::Unreadable,
            Err(err) => {
                push_lookup_err(report, pending.clone(), err);
                return LookupStep::Done;
            }
        };
        if resolved.amount.minor_units == 0 && resolved.amount.currency == Currency::Usd {
            self.release_unreadable(pending.clone(), None, report).await;
            return LookupStep::Done;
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
            Ok(c) => c.resolved_amount.map_or(LookupStep::Unreadable, |amt| {
                LookupStep::Settle(amt, c.basis)
            }),
            Err(WalletError::Rejected(
                BillingRejection::AlreadySettled | BillingRejection::AlreadyReleased,
            )) => {
                report.already_finalized += 1;
                LookupStep::Done
            }
            Err(err) => {
                push_settle_err(report, pending.clone(), resolved.amount, overdue_24h, err);
                LookupStep::Done
            }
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
            Ok(()) => report.settled += 1,
            Err(WalletError::Rejected(
                BillingRejection::AlreadySettled | BillingRejection::AlreadyReleased,
            )) => report.already_finalized += 1,
            Err(WalletError::Rejected(BillingRejection::OverdraftLimitExceeded)) => {
                report.kept_pending += 1;
                report.alerts.push(ScanAlert::SettleOverdraftExceeded {
                    pending,
                    amount,
                    overdue_24h,
                });
            }
            Err(error) => push_settle_err(report, pending, amount, overdue_24h, error),
        }
    }
    async fn release_unreadable(
        &self,
        pending: PendingHold,
        expired_at: Option<UnixMillis>,
        report: &mut ScanReport,
    ) {
        match self
            .wallet
            .release_if_unreadable(&pending.account, &pending.request, &pending.hold)
            .await
        {
            Ok(ReleaseIfUnreadable::Released) => {
                if let Some(released_at) = expired_at {
                    report.released_expired += 1;
                    report.alerts.push(ScanAlert::ExpiredReleased {
                        pending,
                        released_at,
                    });
                } else {
                    report.released_zero_usage += 1;
                }
            }
            Ok(ReleaseIfUnreadable::AlreadyFinalized) => report.already_finalized += 1,
            Ok(ReleaseIfUnreadable::AlreadyResolved) => report.kept_pending += 1,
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use billing::errors::{BillingRejection, WalletError};
    use billing::model::{
        PendingHold, PricingBasis, SellingPriceVersionId, DEFAULT_USD_OVERDRAFT_LIMIT,
    };
    use billing::ports::Wallet;
    use billing_memory::{sample_basis, ManualClock};
    use kernel::model::{
        AccountId, CreditId, Currency, KeyId, Money, RequestId, SignedMoney, UnixMillis,
    };

    use super::{
        HoldScanner, HoldUsageLookup, ResolvedHoldUsage, ScanAlert, ScanReport,
        DEFAULT_SCAN_INTERVAL, EXPIRE_AGE_MILLIS, SETTLE_AGE_MILLIS,
    };
    use crate::testdb::{database_url, schema_pool};
    use crate::{PostgresError, PostgresWallet, ReleaseIfUnreadable};

    fn block<T>(future: impl Future<Output = T>) -> T {
        let rt = ok(tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build());
        rt.block_on(future)
    }
    fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|error| panic!("{error:?}"))
    }
    const fn usd(minor_units: u64) -> Money {
        Money {
            currency: Currency::Usd,
            minor_units,
        }
    }
    const fn signed_usd(minor_units: i64) -> SignedMoney {
        SignedMoney {
            currency: Currency::Usd,
            minor_units,
        }
    }
    fn basis_v(version: &str) -> PricingBasis {
        let mut basis = sample_basis();
        basis.price = SellingPriceVersionId(version.into());
        basis
    }
    fn resolved_usage(minor: u64) -> ResolvedHoldUsage {
        ResolvedHoldUsage {
            amount: usd(minor),
            basis: sample_basis(),
        }
    }
    fn assert_unknown(res: &Result<(), WalletError<PostgresError>>) {
        assert!(matches!(
            res,
            Err(WalletError::Storage(PostgresError::UnknownEntry))
        ));
    }
    async fn funded_wallet(
        now: u64,
        account: &str,
        credit: u64,
    ) -> (PostgresWallet<ManualClock>, AccountId, KeyId) {
        let pool = schema_pool(&database_url()).await;
        ok(PostgresWallet::<ManualClock>::migrate(&pool).await);
        let wl = PostgresWallet::new(pool, ManualClock::new(UnixMillis(now)));
        let ac = AccountId(account.into());
        ok(wl.open_account(&ac, Currency::Usd).await);
        ok(wl.credit(&ac, &CreditId("c-1".into()), usd(credit)).await);
        (wl, ac, KeyId("scan-key".into()))
    }
    const fn counts(rep: &ScanReport) -> [usize; 5] {
        let (sc, st) = (rep.scanned, rep.settled);
        let (zu, ex, kp) = (
            rep.released_zero_usage,
            rep.released_expired,
            rep.kept_pending,
        );
        [sc, st, zu, ex, kp]
    }
    async fn scan<L: HoldUsageLookup>(sc: &HoldScanner<'_, ManualClock, L>, at: u64) -> ScanReport {
        ok(sc.scan_once(UnixMillis(at)).await)
    }
    async fn bal(wl: &PostgresWallet<ManualClock>, ac: &AccountId) -> SignedMoney {
        ok(wl.balance(ac, Currency::Usd).await)
    }
    async fn open_saved(
        wl: &PostgresWallet<ManualClock>,
        ac: &AccountId,
        ky: &KeyId,
        name: &str,
        amount: u64,
    ) -> RequestId {
        let rq = RequestId(name.into());
        let hd = ok(wl.hold(ac, &rq, ky, None, usd(amount)).await);
        ok(wl.save_hold_basis(ac, &rq, &hd, &sample_basis()).await);
        rq
    }
    struct MapLookup(BTreeMap<String, Result<Option<ResolvedHoldUsage>, &'static str>>);
    impl HoldUsageLookup for MapLookup {
        type Error = &'static str;
        fn lookup(
            &self,
            pending: &PendingHold,
            _basis: Option<&PricingBasis>,
        ) -> impl Future<Output = Result<Option<ResolvedHoldUsage>, Self::Error>> + Send {
            std::future::ready(self.0.get(&pending.request.0).cloned().unwrap_or(Ok(None)))
        }
    }
    struct BlockingLookup {
        entered: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        amount: Money,
    }
    impl HoldUsageLookup for BlockingLookup {
        type Error = &'static str;
        fn lookup(
            &self,
            _pending: &PendingHold,
            _basis: Option<&PricingBasis>,
        ) -> impl Future<Output = Result<Option<ResolvedHoldUsage>, Self::Error>> + Send {
            let en = Arc::clone(&self.entered);
            let rel = Arc::clone(&self.release);
            let minor = self.amount.minor_units;
            async move {
                en.store(true, Ordering::SeqCst);
                while !rel.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Ok(Some(resolved_usage(minor)))
            }
        }
    }
    #[test]
    fn scanner_settles_past_1h_and_releases_unreadable_past_24h() {
        block(async {
            assert_eq!(DEFAULT_SCAN_INTERVAL.as_secs(), 600);
            let (wl, ac, ky) = funded_wallet(1_000, "scan-settle", 100).await;
            let rq = RequestId("req-1h".into());
            let hd = ok(wl.hold(&ac, &rq, &ky, None, usd(100)).await);
            ok(wl
                .record_hold_settlement(&ac, &rq, &hd, usd(130), &sample_basis())
                .await);
            let sc = HoldScanner::new(&wl);
            let at = scan(&sc, 1_000 + SETTLE_AGE_MILLIS).await;
            assert_eq!((at.scanned, at.settled), (0, 0));
            let after = scan(&sc, 1_000 + SETTLE_AGE_MILLIS + 1).await;
            assert_eq!(counts(&after), [1, 1, 0, 0, 0]);
            assert_eq!(after.alerts, Vec::new());
            assert_eq!(bal(&wl, &ac).await, signed_usd(-30));
            let (w2, a2, k2) = funded_wallet(2_000, "scan-expire", 80).await;
            let _ = open_saved(&w2, &a2, &k2, "req-unreadable", 50).await;
            let s2 = HoldScanner::new(&w2);
            let mid = scan(&s2, 2_000 + EXPIRE_AGE_MILLIS).await;
            assert_eq!((counts(&mid), mid.alerts), ([1, 0, 0, 0, 1], Vec::new()));
            assert_eq!(bal(&w2, &a2).await, signed_usd(30));
            let exp_at = 2_000 + EXPIRE_AGE_MILLIS + 1;
            let exp = scan(&s2, exp_at).await;
            assert_eq!(counts(&exp), [1, 0, 0, 1, 0]);
            assert!(matches!(
                exp.alerts.as_slice(),
                [ScanAlert::ExpiredReleased { released_at, .. }]
                    if *released_at == UnixMillis(exp_at)
            ));
            assert_eq!(bal(&w2, &a2).await, signed_usd(80));
        });
    }
    #[test]
    fn scanner_keeps_overdrafted_settle_unfinished_past_24h_and_settles_after_credit() {
        block(async {
            let (wl, ac, ky) = funded_wallet(1_000, "scan-overdraft", 100).await;
            let rq = RequestId("req-od".into());
            let hd = ok(wl.hold(&ac, &rq, &ky, None, usd(100)).await);
            let (ba, bb) = (basis_v("v-saved"), basis_v("v-actual"));
            ok(wl.save_hold_basis(&ac, &rq, &hd, &ba).await);
            let huge = usd(100 + DEFAULT_USD_OVERDRAFT_LIMIT + 5);
            assert!(matches!(
                wl.settle(&ac, &rq, &hd, huge, &bb).await,
                Err(WalletError::Rejected(
                    BillingRejection::OverdraftLimitExceeded
                ))
            ));
            let stored = ok(wl.hold_settlement_context(&ac, &rq).await);
            assert_eq!(stored.as_ref().map(|c| &c.basis), Some(&bb));
            let higher = usd(huge.minor_units + 1);
            assert_unknown(&wl.settle(&ac, &rq, &hd, higher, &bb).await);
            let sc = HoldScanner::new(&wl);
            let past = scan(&sc, 1_000 + EXPIRE_AGE_MILLIS + 10).await;
            assert_eq!(counts(&past), [1, 0, 0, 0, 1]);
            assert!(matches!(
                past.alerts.as_slice(),
                [ScanAlert::SettleOverdraftExceeded { amount, overdue_24h: true, .. }]
                    if *amount == huge
            ));
            assert_eq!(ok(wl.held(&ac, &rq).await), usd(100));
            ok(wl.credit(&ac, &CreditId("c-topup".into()), usd(5)).await);
            let retried = scan(&sc, 1_000 + EXPIRE_AGE_MILLIS + 600_010).await;
            assert_eq!((retried.settled, retried.alerts), (1, Vec::new()));
            assert_eq!(bal(&wl, &ac).await, signed_usd(-5_000_000_000));
        });
    }
    #[test]
    fn scanner_external_lookup_context_guards_and_overlapping_scan_serialization() {
        block(async {
            let (wl, ac, ky) = funded_wallet(3_000, "scan-lookup", 300).await;
            let _ = open_saved(&wl, &ac, &ky, "req-recovered", 50).await;
            let _ = open_saved(&wl, &ac, &ky, "req-zero", 40).await;
            let r3 = open_saved(&wl, &ac, &ky, "req-err", 30).await;
            let out = BTreeMap::from([
                ("req-recovered".into(), Ok(Some(resolved_usage(70)))),
                ("req-zero".into(), Ok(Some(resolved_usage(0)))),
                ("req-err".into(), Err("upstream timeout")),
            ]);
            let sc = HoldScanner::with_lookup(&wl, MapLookup(out));
            let rep = scan(&sc, 3_000 + EXPIRE_AGE_MILLIS + 50).await;
            assert_eq!(counts(&rep), [3, 1, 1, 0, 1]);
            assert!(matches!(
                rep.alerts.as_slice(),
                [ScanAlert::LookupFailed { .. }]
            ));
            assert_eq!(bal(&wl, &ac).await, signed_usd(200));
            assert_eq!(ok(wl.held(&ac, &r3).await), usd(30));
            let (wc, a2, k2) = funded_wallet(4_000, "scan-race", 500).await;
            let r1 = RequestId("req-resolved".into());
            let r2 = RequestId("req-closed".into());
            let h1 = ok(wc.hold(&a2, &r1, &k2, None, usd(50)).await);
            let h2 = ok(wc.hold(&a2, &r2, &k2, None, usd(50)).await);
            let (ba, bb) = (basis_v("v-a"), basis_v("v-b"));
            ok(wc
                .record_hold_settlement(&a2, &r1, &h1, usd(100), &ba)
                .await);
            let r_res = ok(wc.release_if_unreadable(&a2, &r1, &h1).await);
            assert_eq!(r_res, ReleaseIfUnreadable::AlreadyResolved);
            assert_unknown(&wc.settle(&a2, &r1, &h1, usd(60), &ba).await);
            assert_unknown(&wc.settle(&a2, &r1, &h1, usd(100), &bb).await);
            assert_eq!(ok(wc.held(&a2, &r1).await), usd(50));
            ok(wc.settle(&a2, &r1, &h1, usd(100), &ba).await);
            ok(wc.settle(&a2, &r2, &h2, usd(50), &ba).await);
            assert_eq!(bal(&wc, &a2).await, signed_usd(350));
            let r_fin = ok(wc.release_if_unreadable(&a2, &r2, &h2).await);
            assert_eq!(r_fin, ReleaseIfUnreadable::AlreadyFinalized);
        });
    }
    #[test]
    fn overlapping_none_scan_cannot_release_hold_while_positive_lookup_is_in_flight() {
        block(async {
            let (wl, ac, ky) = funded_wallet(5_000, "scan-overlap", 200).await;
            let rq = open_saved(&wl, &ac, &ky, "req-ov", 50).await;
            let wl = Arc::new(wl);
            let entered = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let now = UnixMillis(5_000 + EXPIRE_AGE_MILLIS + 10);
            let w_pos = Arc::clone(&wl);
            let lk = BlockingLookup {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                amount: usd(100),
            };
            let pos =
                tokio::spawn(
                    async move { HoldScanner::with_lookup(&w_pos, lk).scan_once(now).await },
                );
            while !entered.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let none_rep = scan(&HoldScanner::new(&wl), now.0).await;
            assert_eq!(counts(&none_rep), [1, 0, 0, 0, 1]);
            assert_eq!(none_rep.alerts, Vec::new());
            assert_eq!(ok(wl.held(&ac, &rq).await), usd(50));
            release.store(true, Ordering::SeqCst);
            let pos_rep = ok(ok(pos.await));
            assert_eq!(counts(&pos_rep), [1, 1, 0, 0, 0]);
            assert_eq!(pos_rep.already_finalized, 0);
            assert_eq!(bal(&wl, &ac).await, signed_usd(100));
        });
    }
}
