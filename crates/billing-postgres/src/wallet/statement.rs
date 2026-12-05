use billing::model::EntryRef;
use kernel::model::{AccountId, CreditId, Currency, Money, RequestId, UnixMillis};
use sqlx::Row;

use super::{currency_code, database, money, PostgresWallet};
use crate::PostgresError;

/// 账户在一个币种下的可用金额和冻结中金额，读自 `balances` 的同一行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountBalances {
    pub available: Money,
    pub held: Money,
}

/// 明细一页的条数，1 到 [`PageSize::MAX`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageSize(u16);

impl PageSize {
    /// 单页条数上限。
    pub const MAX: u16 = 200;

    /// 条数为 0 或超过 [`PageSize::MAX`] 时返回 `None`。
    #[must_use]
    pub fn new(value: u16) -> Option<Self> {
        if value == 0 || value > Self::MAX {
            None
        } else {
            Some(Self(value))
        }
    }

    #[must_use]
    pub fn get(self) -> u16 {
        self.0
    }
}

/// 明细翻页位置：下一页从严格早于 `(at, id)` 的行开始。`id` 是分录的数据库序号，只用来在同一毫秒内定序。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerCursor {
    pub at: UnixMillis,
    pub id: u64,
}

/// 明细里的一行：一次请求的扣费，或一次入账。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerLine {
    pub at: UnixMillis,
    pub reference: EntryRef,
    pub amount: Money,
}

/// 一页明细，从新到旧。`next` 为 `None` 表示没有更早的行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerPage {
    pub lines: Vec<LedgerLine>,
    pub next: Option<LedgerCursor>,
}

const CHARGES: &str = "SELECT e.id, e.at, e.reference, e.amount, FALSE AS is_credit \
    FROM holds AS h \
    JOIN entries AS e ON e.reference = h.request AND e.entry_key = h.hold_key \
    WHERE h.account = $1 AND h.state = 'settled' \
    AND e.account_kind = 'revenue' AND e.reference_kind = 'request' AND e.direction = 'credit' \
    AND e.currency = $2 AND e.at >= $3 AND e.at < $4";

const CREDITS: &str = "SELECT e.id, e.at, e.reference, e.amount, TRUE AS is_credit \
    FROM entries AS e \
    WHERE e.account_kind = 'available' AND e.account_id = $1 AND e.reference_kind = 'credit' \
    AND e.direction = 'credit' AND e.currency = $2 AND e.at >= $3 AND e.at < $4";

impl<C> PostgresWallet<C> {
    /// 只读：账户在 `currency` 下的可用与冻结中金额。
    ///
    /// # Errors
    ///
    /// 账户没有这个币种的余额行时返回 `PostgresError::MissingBalance`。数据库失败或读到负数时返回
    /// `PostgresError::Database` 或 `PostgresError::AmountOutOfRange`。
    pub async fn account_balances(
        &self,
        account: &AccountId,
        currency: Currency,
    ) -> Result<AccountBalances, PostgresError> {
        let row = sqlx::query(
            "SELECT available, held FROM balances WHERE account = $1 AND currency = $2",
        )
        .bind(account.0.as_str())
        .bind(currency_code(currency))
        .fetch_optional(&self.pool)
        .await
        .map_err(database)?;
        let row = row.ok_or(PostgresError::MissingBalance)?;
        Ok(AccountBalances {
            available: money(currency, unsigned(&row, "available")?),
            held: money(currency, unsigned(&row, "held")?),
        })
    }

    /// 只读：账户在 `[since, until)` 内已结算的扣费合计。冻结中的和已释放的不算。
    ///
    /// `since` 不早于 `until` 时合计为 0。
    ///
    /// # Errors
    ///
    /// 数据库失败时返回 `PostgresError::Database`；合计超过 `u64::MAX` 时返回
    /// `PostgresError::AmountOutOfRange`。
    pub async fn charged_between(
        &self,
        account: &AccountId,
        currency: Currency,
        since: UnixMillis,
        until: UnixMillis,
    ) -> Result<Money, PostgresError> {
        let sql =
            format!("SELECT COALESCE(SUM(amount), 0)::TEXT AS total FROM ({CHARGES}) AS charges");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(account.0.as_str())
            .bind(currency_code(currency))
            .bind(clamp(since))
            .bind(clamp(until))
            .fetch_one(&self.pool)
            .await
            .map_err(database)?;
        let total: String = row.try_get("total").map_err(database)?;
        let minor_units = total
            .parse::<u64>()
            .map_err(|_| PostgresError::AmountOutOfRange)?;
        Ok(money(currency, minor_units))
    }

    /// 只读：账户在 `[since, until)` 内的明细，从新到旧，每页最多 `size` 行，用 `after` 翻页。
    ///
    /// 只含两类行：已结算的请求扣费，和入账。同一毫秒内按分录序号从大到小。
    ///
    /// # Errors
    ///
    /// 数据库失败或读到坏数据时返回 `PostgresError::Database` 或 `PostgresError::AmountOutOfRange`。
    pub async fn ledger_page(
        &self,
        account: &AccountId,
        currency: Currency,
        since: UnixMillis,
        until: UnixMillis,
        after: Option<LedgerCursor>,
        size: PageSize,
    ) -> Result<LedgerPage, PostgresError> {
        let sql = format!(
            "SELECT id, at, reference, amount, is_credit FROM ({CHARGES} UNION ALL {CREDITS}) AS lines \
             WHERE ($5::BIGINT IS NULL OR (at, id) < ($5::BIGINT, $6::BIGINT)) \
             ORDER BY at DESC, id DESC LIMIT $7"
        );
        let limit = i64::from(size.get()) + 1;
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(account.0.as_str())
            .bind(currency_code(currency))
            .bind(clamp(since))
            .bind(clamp(until))
            .bind(after.map(|cursor| clamp(cursor.at)))
            .bind(after.map(|cursor| i64::try_from(cursor.id).unwrap_or(i64::MAX)))
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(database)?;
        let size = usize::from(size.get());
        let mut lines = Vec::new();
        let mut last = None;
        for row in rows.iter().take(size) {
            let (line, id) = line_from_row(row, currency)?;
            last = Some(LedgerCursor { at: line.at, id });
            lines.push(line);
        }
        let next = if rows.len() > size { last } else { None };
        Ok(LedgerPage { lines, next })
    }
}

fn clamp(value: UnixMillis) -> i64 {
    i64::try_from(value.0).unwrap_or(i64::MAX)
}

fn unsigned(row: &sqlx::postgres::PgRow, name: &str) -> Result<u64, PostgresError> {
    let value: i64 = row.try_get(name).map_err(database)?;
    u64::try_from(value).map_err(|_| PostgresError::AmountOutOfRange)
}

fn line_from_row(
    row: &sqlx::postgres::PgRow,
    currency: Currency,
) -> Result<(LedgerLine, u64), PostgresError> {
    let reference: String = row.try_get("reference").map_err(database)?;
    let is_credit: bool = row.try_get("is_credit").map_err(database)?;
    let reference = if is_credit {
        EntryRef::Credit(CreditId(reference))
    } else {
        EntryRef::Request(RequestId(reference))
    };
    Ok((
        LedgerLine {
            at: UnixMillis(unsigned(row, "at")?),
            reference,
            amount: money(currency, unsigned(row, "amount")?),
        },
        unsigned(row, "id")?,
    ))
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use billing::model::EntryRef;
    use billing::ports::Wallet;
    use billing_memory::{sample_basis, ManualClock};
    use kernel::model::{AccountId, CreditId, Currency, KeyId, Money, RequestId, UnixMillis};

    use super::{AccountBalances, LedgerCursor, LedgerLine, PageSize};
    use crate::testdb::{database_url, schema_pool};
    use crate::{PostgresError, PostgresWallet};

    fn block<T>(future: impl Future<Output = T>) -> T {
        match tokio::runtime::Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .build()
        {
            Ok(runtime) => runtime.block_on(future),
            Err(error) => panic!("{error}"),
        }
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

    fn account(name: &str) -> AccountId {
        AccountId(String::from(name))
    }

    fn request(name: &str) -> RequestId {
        RequestId(String::from(name))
    }

    fn size(value: u16) -> PageSize {
        match PageSize::new(value) {
            Some(size) => size,
            None => panic!("{value}"),
        }
    }

    async fn pool() -> sqlx::PgPool {
        let pool = schema_pool(&database_url()).await;
        ok(PostgresWallet::<ManualClock>::migrate(&pool).await);
        pool
    }

    fn at(pool: &sqlx::PgPool, now: u64) -> PostgresWallet<ManualClock> {
        PostgresWallet::new(pool.clone(), ManualClock::new(UnixMillis(now)))
    }

    async fn fund(
        wallet: &PostgresWallet<ManualClock>,
        owner: &AccountId,
        credit: &str,
        amount: u64,
    ) {
        ok(wallet.open_account(owner, Currency::Usd).await);
        ok(wallet
            .credit(owner, &CreditId(String::from(credit)), usd(amount))
            .await);
    }

    async fn spend(
        wallet: &PostgresWallet<ManualClock>,
        owner: &AccountId,
        key: &str,
        name: &str,
        frozen: u64,
        settled: u64,
    ) {
        let key = KeyId(String::from(key));
        let name = request(name);
        let hold = ok(wallet.hold(owner, &name, &key, None, usd(frozen)).await);
        ok(wallet
            .settle(owner, &name, &hold, usd(settled), &sample_basis())
            .await);
    }

    async fn all_lines(wallet: &PostgresWallet<ManualClock>, owner: &AccountId) -> Vec<LedgerLine> {
        let page = ok(wallet
            .ledger_page(
                owner,
                Currency::Usd,
                UnixMillis(0),
                UnixMillis(u64::MAX),
                None,
                size(PageSize::MAX),
            )
            .await);
        assert_eq!(page.next, None);
        page.lines
    }

    fn charge(at: u64, name: &str, amount: u64) -> LedgerLine {
        LedgerLine {
            at: UnixMillis(at),
            reference: EntryRef::Request(request(name)),
            amount: usd(amount),
        }
    }

    fn credit_line(at: u64, name: &str, amount: u64) -> LedgerLine {
        LedgerLine {
            at: UnixMillis(at),
            reference: EntryRef::Credit(CreditId(String::from(name))),
            amount: usd(amount),
        }
    }

    async fn scenario(pool: &sqlx::PgPool) -> (PostgresWallet<ManualClock>, AccountId, AccountId) {
        let (a, b) = (account("a"), account("b"));
        let wallet = at(pool, 1);
        fund(&wallet, &a, "c-a", 1000).await;
        fund(&wallet, &b, "c-b", 500).await;
        spend(&at(pool, 100), &a, "ka", "r1", 50, 30).await;
        spend(&at(pool, 150), &b, "kb", "r1", 7, 7).await;
        spend(&at(pool, 200), &a, "ka", "r2", 40, 40).await;
        let open = at(pool, 300);
        ok(open
            .hold(
                &a,
                &request("open"),
                &KeyId(String::from("ka")),
                None,
                usd(10),
            )
            .await);
        let gone = at(pool, 400);
        let hold = ok(gone
            .hold(
                &a,
                &request("gone"),
                &KeyId(String::from("ka")),
                None,
                usd(10),
            )
            .await);
        ok(gone.release(&a, &request("gone"), &hold).await);
        spend(&at(pool, 500), &a, "ka", "r3", 25, 25).await;
        spend(&at(pool, 600), &a, "ka", "free", 5, 0).await;
        (wallet, a, b)
    }

    #[test]
    fn page_size_accepts_one_through_max() {
        assert_eq!(PageSize::new(0), None);
        assert_eq!(PageSize::new(PageSize::MAX + 1), None);
        assert_eq!(PageSize::new(u16::MAX), None);
        assert_eq!(PageSize::new(1).map(PageSize::get), Some(1));
        assert_eq!(
            PageSize::new(PageSize::MAX).map(PageSize::get),
            Some(PageSize::MAX)
        );
    }

    #[test]
    fn balances_report_available_and_held_for_one_account() {
        block(async {
            let pool = pool().await;
            let (wallet, a, b) = scenario(&pool).await;
            assert_eq!(
                ok(wallet.account_balances(&a, Currency::Usd).await),
                AccountBalances {
                    available: usd(1000 - 30 - 40 - 10 - 25),
                    held: usd(10),
                }
            );
            assert_eq!(
                ok(wallet.account_balances(&b, Currency::Usd).await),
                AccountBalances {
                    available: usd(500 - 7),
                    held: usd(0),
                }
            );
            assert!(matches!(
                wallet
                    .account_balances(&account("nobody"), Currency::Usd)
                    .await,
                Err(PostgresError::MissingBalance)
            ));
            assert!(matches!(
                wallet.account_balances(&a, Currency::Cny).await,
                Err(PostgresError::MissingBalance)
            ));
        });
    }

    #[test]
    fn balances_agree_with_the_wallet_balance() {
        block(async {
            let pool = pool().await;
            let (wallet, a, _) = scenario(&pool).await;
            let balances = ok(wallet.account_balances(&a, Currency::Usd).await);
            assert_eq!(
                ok(wallet.balance(&a, Currency::Usd).await),
                balances.available
            );
        });
    }

    #[test]
    fn charged_between_counts_settled_charges_in_a_half_open_range() {
        block(async {
            let pool = pool().await;
            let (wallet, a, b) = scenario(&pool).await;
            let charged = |since: u64, until: u64| {
                let wallet = &wallet;
                let a = &a;
                async move {
                    ok(wallet
                        .charged_between(a, Currency::Usd, UnixMillis(since), UnixMillis(until))
                        .await)
                }
            };
            assert_eq!(charged(0, u64::MAX).await, usd(95));
            assert_eq!(charged(100, 200).await, usd(30));
            assert_eq!(charged(100, 201).await, usd(70));
            assert_eq!(charged(101, 200).await, usd(0));
            assert_eq!(charged(200, 201).await, usd(40));
            assert_eq!(charged(500, 501).await, usd(25));
            assert_eq!(charged(300, 500).await, usd(0));
            assert_eq!(charged(600, 601).await, usd(0));
            assert_eq!(charged(200, 200).await, usd(0));
            assert_eq!(charged(500, 100).await, usd(0));
            assert_eq!(
                ok(wallet
                    .charged_between(&b, Currency::Usd, UnixMillis(0), UnixMillis(u64::MAX))
                    .await),
                usd(7)
            );
            assert_eq!(
                ok(wallet
                    .charged_between(
                        &account("nobody"),
                        Currency::Usd,
                        UnixMillis(0),
                        UnixMillis(u64::MAX)
                    )
                    .await),
                usd(0)
            );
            assert_eq!(
                ok(wallet
                    .charged_between(&a, Currency::Cny, UnixMillis(0), UnixMillis(u64::MAX))
                    .await),
                Money {
                    currency: Currency::Cny,
                    minor_units: 0,
                }
            );
        });
    }

    #[test]
    fn charged_between_sums_past_the_i64_range() {
        block(async {
            let pool = pool().await;
            let wallet = at(&pool, 1);
            let a = account("big");
            ok(wallet.open_account(&a, Currency::Usd).await);
            for (index, name) in ["x", "y"].into_iter().enumerate() {
                ok(sqlx::query(
                    "INSERT INTO holds (account, request, hold_key, currency, amount, state, created_at, hold_token) VALUES ($1, $2, 'k', 'usd', $3, 'settled', 0, $2)",
                )
                .bind("big")
                .bind(name)
                .bind(i64::MAX)
                .execute(&pool)
                .await);
                ok(sqlx::query(
                    "INSERT INTO entries (reference, reference_kind, account_kind, account_id, entry_key, direction, currency, amount, at) VALUES ($1, 'request', 'revenue', NULL, 'k', 'credit', 'usd', $2, $3)",
                )
                .bind(name)
                .bind(i64::MAX)
                .bind(i64::try_from(index).unwrap_or(0))
                .execute(&pool)
                .await);
            }
            let total = ok(wallet
                .charged_between(&a, Currency::Usd, UnixMillis(0), UnixMillis(10))
                .await);
            assert_eq!(total, usd(u64::try_from(i64::MAX).unwrap_or(0) * 2));
        });
    }

    #[test]
    fn ledger_lists_charges_and_credits_newest_first() {
        block(async {
            let pool = pool().await;
            let (wallet, a, b) = scenario(&pool).await;
            assert_eq!(
                all_lines(&wallet, &a).await,
                vec![
                    charge(500, "r3", 25),
                    charge(200, "r2", 40),
                    charge(100, "r1", 30),
                    credit_line(1, "c-a", 1000),
                ]
            );
            assert_eq!(
                all_lines(&wallet, &b).await,
                vec![charge(150, "r1", 7), credit_line(1, "c-b", 500)]
            );
            assert_eq!(all_lines(&wallet, &account("nobody")).await, vec![]);
            let cny = ok(wallet
                .ledger_page(
                    &a,
                    Currency::Cny,
                    UnixMillis(0),
                    UnixMillis(u64::MAX),
                    None,
                    size(10),
                )
                .await);
            assert!(cny.lines.is_empty() && cny.next.is_none());
        });
    }

    #[test]
    fn ledger_respects_the_half_open_range() {
        block(async {
            let pool = pool().await;
            let (wallet, a, _) = scenario(&pool).await;
            let lines = |since: u64, until: u64| {
                let wallet = &wallet;
                let a = &a;
                async move {
                    ok(wallet
                        .ledger_page(
                            a,
                            Currency::Usd,
                            UnixMillis(since),
                            UnixMillis(until),
                            None,
                            size(10),
                        )
                        .await)
                    .lines
                }
            };
            assert_eq!(
                lines(100, 201).await,
                vec![charge(200, "r2", 40), charge(100, "r1", 30)]
            );
            assert_eq!(lines(101, 200).await, vec![]);
            assert_eq!(lines(1, 2).await, vec![credit_line(1, "c-a", 1000)]);
            assert_eq!(lines(500, 100).await, vec![]);
        });
    }

    #[test]
    fn ledger_pages_chain_through_the_cursor() {
        block(async {
            let pool = pool().await;
            let (wallet, a, _) = scenario(&pool).await;
            let page = |after: Option<LedgerCursor>, rows: u16| {
                let wallet = &wallet;
                let a = &a;
                async move {
                    ok(wallet
                        .ledger_page(
                            a,
                            Currency::Usd,
                            UnixMillis(0),
                            UnixMillis(u64::MAX),
                            after,
                            size(rows),
                        )
                        .await)
                }
            };
            let first = page(None, 2).await;
            assert_eq!(
                first.lines,
                vec![charge(500, "r3", 25), charge(200, "r2", 40)]
            );
            let Some(cursor) = first.next else {
                panic!("first page must have a next cursor");
            };
            assert_eq!(cursor.at, UnixMillis(200));
            let second = page(Some(cursor), 2).await;
            assert_eq!(
                second.lines,
                vec![charge(100, "r1", 30), credit_line(1, "c-a", 1000)]
            );
            assert_eq!(second.next, None);
            let exact = page(None, 4).await;
            assert_eq!(exact.lines.len(), 4);
            assert_eq!(exact.next, None);
            let short = page(None, 3).await;
            assert_eq!(short.lines.len(), 3);
            assert!(short.next.is_some());
            let rest = page(short.next, 3).await;
            assert_eq!(rest.lines, vec![credit_line(1, "c-a", 1000)]);
            assert_eq!(rest.next, None);
        });
    }

    #[test]
    fn ledger_paging_keeps_rows_that_share_a_millisecond() {
        block(async {
            let pool = pool().await;
            let (wallet, a, _) = scenario(&pool).await;
            let same = at(&pool, 700);
            for (name, amount) in [("t1", 1), ("t2", 2), ("t3", 3)] {
                spend(&same, &a, "ka", name, 3, amount).await;
            }
            let full = all_lines(&wallet, &a).await;
            assert_eq!(
                full[..3],
                [
                    charge(700, "t3", 3),
                    charge(700, "t2", 2),
                    charge(700, "t1", 1)
                ]
            );
            assert_eq!(full.len(), 7);
            let mut seen = Vec::new();
            let mut after = None;
            for _ in 0..20 {
                let page = ok(wallet
                    .ledger_page(
                        &a,
                        Currency::Usd,
                        UnixMillis(0),
                        UnixMillis(u64::MAX),
                        after,
                        size(1),
                    )
                    .await);
                assert_eq!(page.lines.len(), 1);
                seen.extend(page.lines);
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(seen, full);
        });
    }

    #[test]
    fn charge_lines_add_up_to_the_charged_total() {
        block(async {
            let pool = pool().await;
            let (wallet, a, _) = scenario(&pool).await;
            let total: u64 = all_lines(&wallet, &a)
                .await
                .iter()
                .filter(|line| matches!(line.reference, EntryRef::Request(_)))
                .map(|line| line.amount.minor_units)
                .sum();
            let charged = ok(wallet
                .charged_between(&a, Currency::Usd, UnixMillis(0), UnixMillis(u64::MAX))
                .await);
            assert_eq!(charged, usd(total));
        });
    }

    #[test]
    fn statement_indexes_exist_after_migration() {
        block(async {
            let pool = pool().await;
            let names: Vec<String> = ok(sqlx::query_scalar(
                "SELECT indexname FROM pg_indexes WHERE schemaname = current_schema() AND indexname IN ('entries_revenue_by_hold', 'entries_credit_by_account') ORDER BY indexname",
            )
            .fetch_all(&pool)
            .await);
            assert_eq!(
                names,
                ["entries_credit_by_account", "entries_revenue_by_hold"]
            );
        });
    }
}
