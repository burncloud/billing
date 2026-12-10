use billing::model::EntryRef;
use kernel::model::{AccountId, CreditId, Currency, Money, RequestId, SignedMoney, UnixMillis};
use sqlx::Row;

use super::{currency_code, database, money, signed_money, PostgresWallet};
use crate::PostgresError;

/// 账户在一个币种下的可用金额（含负余额，不截断为 0）和冻结中金额，读自 `balances` 的同一行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountBalances {
    /// 当前可用余额（含负余额，不截断为 0）。
    pub available: SignedMoney,
    /// 当前冻结中的金额。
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

    /// 取出底层的单页条数值。
    #[must_use]
    pub fn get(self) -> u16 {
        self.0
    }
}

/// 明细翻页位置：下一页从严格早于 `(at, id)` 的行开始。`id` 是分录的数据库序号，只用来在同一毫秒内定序。
/// `at` 超过 `i64::MAX` 时下一页从最新一行开始；`id` 超过 `i64::MAX` 时同一毫秒的行都算更早。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerCursor {
    /// 游标所在行的分录时间戳。
    pub at: UnixMillis,
    /// 游标所在行的数据库分录序号。
    pub id: u64,
}

/// 明细里的一行：一次请求的扣费，或一次入账。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerLine {
    /// 该笔明细发生的时间戳。
    pub at: UnixMillis,
    /// 关联的业务引用（请求号或入账单号）。
    pub reference: EntryRef,
    /// 该笔明细的金额。
    pub amount: Money,
}

/// 一页明细，从新到旧。`next` 为 `None` 表示没有更早的行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerPage {
    /// 当前页按从新到旧排列的明细行。
    pub lines: Vec<LedgerLine>,
    /// 下一页游标；没有更早记录时为 `None`。
    pub next: Option<LedgerCursor>,
}

const CHARGES: &str = "SELECT e.id, e.at, e.reference, e.amount, FALSE AS is_credit \
    FROM holds AS h \
    JOIN entries AS e ON e.account_kind = 'held' AND e.account_id = h.account \
    AND e.reference_kind = 'request' AND e.reference = h.request AND e.entry_key = h.hold_key \
    AND e.direction = 'debit' \
    JOIN LATERAL ( \
        SELECT MIN(d.id) FILTER (WHERE d.account_kind = 'held' AND d.direction = 'debit') AS first_debit, \
        COUNT(*) FILTER (WHERE d.account_kind = 'held' AND d.direction = 'debit') AS debits, \
        COUNT(*) FILTER (WHERE d.account_kind = 'available' AND d.direction = 'credit') AS refunds \
        FROM entries AS d \
        WHERE d.account_id = h.account AND d.reference_kind = 'request' \
        AND d.reference = h.request AND d.entry_key = h.hold_key \
    ) AS settlement ON TRUE \
    WHERE h.account = $1 AND h.state = 'settled' AND e.currency = $2 \
    AND e.at >= $3 AND e.at <= $4 \
    AND e.id = settlement.first_debit AND settlement.debits > settlement.refunds";

const CREDITS: &str = "SELECT e.id, e.at, e.reference, e.amount, TRUE AS is_credit \
    FROM entries AS e \
    WHERE e.account_kind = 'available' AND e.account_id = $1 AND e.reference_kind = 'credit' \
    AND e.direction = 'credit' AND e.currency = $2 AND e.at >= $3 AND e.at <= $4";

impl<C> PostgresWallet<C> {
    /// 只读：账户在 `currency` 下的真实可用金额（含负余额，不截断为 0）与冻结中金额。
    ///
    /// # Errors
    ///
    /// 账户没有这个币种的余额行时返回 `PostgresError::MissingBalance`。数据库失败或冻结额为负数时返回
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
        let available: i64 = row.try_get("available").map_err(database)?;
        Ok(AccountBalances {
            available: signed_money(currency, available),
            held: money(currency, unsigned(&row, "held")?),
        })
    }

    /// 只读：账户在 `[since, until)` 内已结算的扣费合计。冻结中的和已释放的不算，实际扣费为 0 的结算也不算。
    ///
    /// 扣费只取本账户已结算冻结的 `held` 借方分录，不看没有账户的收入分录（同一请求号和 key 在不同账户下可以
    /// 各结算一次）：一次结算先写扣费那条再写退回那条，同一请求序号最小的一条是扣费；借方分录不比本账户同一
    /// 请求的 `available` 贷方（退回）分录多时，实际扣费为 0。
    ///
    /// `since` 不早于 `until` 时合计为 0，不访问数据库。时间超过 `i64::MAX`（`entries.at` 的上限）时：
    /// `since` 超过则没有任何行可匹配，合计为 0；`until` 超过则等于不设上限。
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
        let Some((from, to)) = bounds(since, until) else {
            return Ok(money(currency, 0));
        };
        let sql =
            format!("SELECT COALESCE(SUM(amount), 0)::TEXT AS total FROM ({CHARGES}) AS charges");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(account.0.as_str())
            .bind(currency_code(currency))
            .bind(from)
            .bind(to)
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
    /// 只含两类行：已结算的请求扣费，和入账。同一毫秒内按分录序号从大到小。`since` 不早于 `until` 时返回空页，
    /// 不访问数据库；超过 `i64::MAX` 的时间和游标按 [`LedgerCursor`] 与 `charged_between` 的口径处理。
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
        let Some((from, to)) = bounds(since, until) else {
            return Ok(LedgerPage {
                lines: Vec::new(),
                next: None,
            });
        };
        let sql = format!(
            "SELECT id, at, reference, amount, is_credit FROM ({CHARGES} UNION ALL {CREDITS}) AS lines \
             WHERE ($5::BIGINT IS NULL OR (at, id) < ($5::BIGINT, $6::BIGINT)) \
             ORDER BY at DESC, id DESC LIMIT $7"
        );
        let limit = i64::from(size.get()) + 1;
        let cursor = cursor_bound(after);
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(account.0.as_str())
            .bind(currency_code(currency))
            .bind(from)
            .bind(to)
            .bind(cursor.map(|(at, _)| at))
            .bind(cursor.map(|(_, id)| id))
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

fn bounds(since: UnixMillis, until: UnixMillis) -> Option<(i64, i64)> {
    if since.0 >= until.0 {
        return None;
    }
    let from = i64::try_from(since.0).ok()?;
    let to = i64::try_from(until.0 - 1).unwrap_or(i64::MAX);
    Some((from, to))
}

fn cursor_bound(after: Option<LedgerCursor>) -> Option<(i64, i64)> {
    let cursor = after?;
    let at = i64::try_from(cursor.at.0).ok()?;
    match i64::try_from(cursor.id) {
        Ok(id) => Some((at, id)),
        Err(_) => at.checked_add(1).map(|next| (next, 0)),
    }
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

    use billing::model::{EntryRef, HoldId};
    use billing::ports::Wallet;
    use billing_memory::{sample_basis, ManualClock};
    use kernel::model::{
        AccountId, CreditId, Currency, KeyId, Money, RequestId, SignedMoney, UnixMillis,
    };

    use super::{AccountBalances, LedgerCursor, LedgerLine, LedgerPage, PageSize};
    use crate::testdb::{database_url, schema_pool};
    use crate::{PostgresError, PostgresWallet};

    type Wal = PostgresWallet<ManualClock>;
    const TOP: u64 = i64::MAX as u64;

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

    fn signed_usd(minor_units: i64) -> SignedMoney {
        SignedMoney {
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

    fn at(pool: &sqlx::PgPool, now: u64) -> Wal {
        PostgresWallet::new(pool.clone(), ManualClock::new(UnixMillis(now)))
    }

    async fn fund(wallet: &Wal, owner: &AccountId, credit: &str, amount: u64) {
        ok(wallet.open_account(owner, Currency::Usd).await);
        let id = CreditId(String::from(credit));
        ok(wallet.credit(owner, &id, usd(amount)).await);
    }

    async fn freeze(wallet: &Wal, owner: &AccountId, name: &str, frozen: u64) -> HoldId {
        let key = KeyId(String::from("ka"));
        ok(wallet
            .hold(owner, &request(name), &key, None, usd(frozen))
            .await)
    }

    async fn spend(wallet: &Wal, owner: &AccountId, name: &str, frozen: u64, settled: u64) {
        let hold = freeze(wallet, owner, name, frozen).await;
        ok(wallet
            .settle(owner, &request(name), &hold, usd(settled), &sample_basis())
            .await);
    }

    async fn sum(wallet: &Wal, owner: &AccountId, since: u64, until: u64) -> Money {
        let (since, until) = (UnixMillis(since), UnixMillis(until));
        ok(wallet
            .charged_between(owner, Currency::Usd, since, until)
            .await)
    }

    async fn page(
        wallet: &Wal,
        owner: &AccountId,
        range: (u64, u64),
        after: Option<LedgerCursor>,
        rows: u16,
    ) -> LedgerPage {
        let (since, until) = (UnixMillis(range.0), UnixMillis(range.1));
        let size = size(rows);
        ok(wallet
            .ledger_page(owner, Currency::Usd, since, until, after, size)
            .await)
    }

    async fn lines_in(wallet: &Wal, owner: &AccountId, range: (u64, u64)) -> Vec<LedgerLine> {
        let page = page(wallet, owner, range, None, PageSize::MAX).await;
        assert_eq!(page.next, None);
        page.lines
    }

    async fn all_lines(wallet: &Wal, owner: &AccountId) -> Vec<LedgerLine> {
        lines_in(wallet, owner, (0, u64::MAX)).await
    }

    async fn charges_of(wallet: &Wal, owner: &AccountId) -> Vec<LedgerLine> {
        let mut lines = all_lines(wallet, owner).await;
        lines.retain(|line| matches!(line.reference, EntryRef::Request(_)));
        lines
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

    async fn scenario(pool: &sqlx::PgPool) -> (Wal, AccountId, AccountId) {
        let (a, b) = (account("a"), account("b"));
        let wallet = at(pool, 1);
        fund(&wallet, &a, "c-a", 1000).await;
        fund(&wallet, &b, "c-b", 500).await;
        spend(&at(pool, 100), &a, "r1", 50, 30).await;
        spend(&at(pool, 150), &b, "r1", 7, 7).await;
        spend(&at(pool, 200), &a, "r2", 40, 40).await;
        freeze(&at(pool, 300), &a, "open", 10).await;
        let gone = at(pool, 400);
        let hold = freeze(&gone, &a, "gone", 10).await;
        ok(gone.release(&a, &request("gone"), &hold).await);
        spend(&at(pool, 500), &a, "r3", 25, 25).await;
        spend(&at(pool, 600), &a, "free", 5, 0).await;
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
            let balances = |owner: AccountId| {
                let wallet = &wallet;
                async move { wallet.account_balances(&owner, Currency::Usd).await }
            };
            assert_eq!(
                ok(balances(a.clone()).await),
                AccountBalances {
                    available: signed_usd(1000 - 30 - 40 - 10 - 25),
                    held: usd(10),
                }
            );
            assert_eq!(
                ok(balances(b).await),
                AccountBalances {
                    available: signed_usd(500 - 7),
                    held: usd(0),
                }
            );
            assert!(matches!(
                balances(account("nobody")).await,
                Err(PostgresError::MissingBalance)
            ));
            assert!(matches!(
                wallet.account_balances(&a, Currency::Cny).await,
                Err(PostgresError::MissingBalance)
            ));
            let seen = ok(wallet.account_balances(&a, Currency::Usd).await);
            assert_eq!(ok(wallet.balance(&a, Currency::Usd).await), seen.available);
        });
    }

    #[test]
    fn charged_between_counts_settled_charges_in_a_half_open_range() {
        block(async {
            let pool = pool().await;
            let (wallet, a, b) = scenario(&pool).await;
            for (since, until, total) in [
                (0, u64::MAX, 95),
                (100, 200, 30),
                (100, 201, 70),
                (101, 200, 0),
                (200, 201, 40),
                (500, 501, 25),
                (300, 500, 0),
                (600, 601, 0),
                (200, 200, 0),
                (500, 100, 0),
            ] {
                assert_eq!(sum(&wallet, &a, since, until).await, usd(total));
            }
            assert_eq!(sum(&wallet, &b, 0, u64::MAX).await, usd(7));
            assert_eq!(sum(&wallet, &account("nobody"), 0, u64::MAX).await, usd(0));
            let cny = wallet
                .charged_between(&a, Currency::Cny, UnixMillis(0), UnixMillis(u64::MAX))
                .await;
            assert_eq!(ok(cny).minor_units, 0);
            let lines = charges_of(&wallet, &a).await;
            let added: u64 = lines.iter().map(|line| line.amount.minor_units).sum();
            assert_eq!(usd(added), sum(&wallet, &a, 0, u64::MAX).await);
        });
    }

    #[test]
    fn charged_between_sums_past_the_i64_range() {
        block(async {
            let pool = pool().await;
            let wallet = at(&pool, 1);
            ok(wallet.open_account(&account("big"), Currency::Usd).await);
            for (index, name) in ["x", "y"].into_iter().enumerate() {
                ok(sqlx::query(
                    "INSERT INTO holds (account, request, hold_key, currency, amount, state, created_at, hold_token) VALUES ('big', $1, 'k', 'usd', $2, 'settled', 0, $1)",
                )
                .bind(name)
                .bind(i64::MAX)
                .execute(&pool)
                .await);
                ok(sqlx::query(
                    "INSERT INTO entries (reference, reference_kind, account_kind, account_id, entry_key, direction, currency, amount, at) VALUES ($1, 'request', 'held', 'big', 'k', 'debit', 'usd', $2, $3)",
                )
                .bind(name)
                .bind(i64::MAX)
                .bind(i64::try_from(index).unwrap_or(0))
                .execute(&pool)
                .await);
            }
            assert_eq!(sum(&wallet, &account("big"), 0, 10).await, usd(TOP * 2));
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
            let cny = wallet
                .ledger_page(
                    &a,
                    Currency::Cny,
                    UnixMillis(0),
                    UnixMillis(u64::MAX),
                    None,
                    size(10),
                )
                .await;
            assert_eq!(
                ok(cny),
                LedgerPage {
                    lines: vec![],
                    next: None
                }
            );
            let ranged = |since, until| lines_in(&wallet, &a, (since, until));
            assert_eq!(
                ranged(100, 201).await,
                vec![charge(200, "r2", 40), charge(100, "r1", 30)]
            );
            assert_eq!(ranged(101, 200).await, vec![]);
            assert_eq!(ranged(1, 2).await, vec![credit_line(1, "c-a", 1000)]);
            assert_eq!(ranged(500, 100).await, vec![]);
        });
    }

    #[test]
    fn ledger_pages_chain_through_the_cursor() {
        block(async {
            let pool = pool().await;
            let (wallet, a, _) = scenario(&pool).await;
            let range = (0, u64::MAX);
            let first = page(&wallet, &a, range, None, 2).await;
            assert_eq!(
                first.lines,
                vec![charge(500, "r3", 25), charge(200, "r2", 40)]
            );
            let Some(cursor) = first.next else {
                panic!("first page must have a next cursor");
            };
            assert_eq!(cursor.at, UnixMillis(200));
            let second = page(&wallet, &a, range, Some(cursor), 2).await;
            assert_eq!(
                second.lines,
                vec![charge(100, "r1", 30), credit_line(1, "c-a", 1000)]
            );
            assert_eq!(second.next, None);
            let exact = page(&wallet, &a, range, None, 4).await;
            assert_eq!((exact.lines.len(), exact.next), (4, None));
            let short = page(&wallet, &a, range, None, 3).await;
            assert_eq!(short.lines.len(), 3);
            assert!(short.next.is_some());
            let rest = page(&wallet, &a, range, short.next, 3).await;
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
                spend(&same, &a, name, 3, amount).await;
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
                let one = page(&wallet, &a, (0, u64::MAX), after, 1).await;
                assert_eq!(one.lines.len(), 1);
                seen.extend(one.lines);
                after = one.next;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(seen, full);
        });
    }

    #[test]
    fn statement_indexes_exist_after_migration() {
        block(async {
            let pool = pool().await;
            let names: Vec<String> = ok(sqlx::query_scalar(
                "SELECT indexname FROM pg_indexes WHERE schemaname = current_schema() AND indexname IN ('entries_held_debit_by_account', 'entries_request_by_account', 'entries_credit_by_account') ORDER BY indexname",
            )
            .fetch_all(&pool)
            .await);
            assert_eq!(
                names,
                [
                    "entries_credit_by_account",
                    "entries_held_debit_by_account",
                    "entries_request_by_account"
                ]
            );
        });
    }

    #[test]
    fn two_accounts_settling_the_same_request_and_key_do_not_leak() {
        block(async {
            let pool = pool().await;
            let wallet = at(&pool, 1);
            let (a, b, c) = (account("a"), account("b"), account("c"));
            for (owner, credit) in [(&a, "c-a"), (&b, "c-b"), (&c, "c-c")] {
                fund(&wallet, owner, credit, 1000).await;
            }
            for (now, owner, name, frozen, settled) in [
                (100, &a, "same", 10, 10),
                (100, &b, "same", 10, 10),
                (100, &c, "same", 50, 30),
                (200, &a, "other", 40, 15),
                (200, &c, "other", 40, 25),
                (300, &b, "other", 20, 10),
            ] {
                spend(&at(&pool, now), owner, name, frozen, settled).await;
            }
            for (owner, total, expected) in [
                (
                    &a,
                    25,
                    vec![charge(200, "other", 15), charge(100, "same", 10)],
                ),
                (
                    &b,
                    20,
                    vec![charge(300, "other", 10), charge(100, "same", 10)],
                ),
                (
                    &c,
                    55,
                    vec![charge(200, "other", 25), charge(100, "same", 30)],
                ),
            ] {
                assert_eq!(sum(&wallet, owner, 0, u64::MAX).await, usd(total));
                assert_eq!(charges_of(&wallet, owner).await, expected);
            }
            let same_ms = lines_in(&wallet, &a, (100, 101)).await;
            assert_eq!(same_ms, vec![charge(100, "same", 10)]);
        });
    }

    #[test]
    fn a_refund_equal_to_the_charge_still_counts_the_charge_once() {
        block(async {
            let pool = pool().await;
            let wallet = at(&pool, 1);
            let (a, b) = (account("a"), account("b"));
            fund(&wallet, &a, "c-a", 100).await;
            fund(&wallet, &b, "c-b", 100).await;
            for (now, owner, name, settled) in [
                (100, &a, "half", 10),
                (100, &b, "half", 10),
                (110, &a, "zero", 0),
                (110, &b, "zero", 0),
                (120, &a, "full", 20),
            ] {
                spend(&at(&pool, now), owner, name, 20, settled).await;
            }
            assert_eq!(
                charges_of(&wallet, &a).await,
                vec![charge(120, "full", 20), charge(100, "half", 10)]
            );
            assert_eq!(charges_of(&wallet, &b).await, vec![charge(100, "half", 10)]);
            assert_eq!(sum(&wallet, &a, 0, u64::MAX).await, usd(30));
            assert_eq!(sum(&wallet, &b, 0, u64::MAX).await, usd(10));
        });
    }

    #[test]
    fn empty_ranges_never_touch_the_database() {
        block(async {
            let pool = pool().await;
            let wallet = at(&pool, 1);
            let a = account("a");
            fund(&wallet, &a, "c-a", 100).await;
            pool.close().await;
            let closed = wallet
                .charged_between(&a, Currency::Usd, UnixMillis(0), UnixMillis(10))
                .await;
            assert!(closed.is_err());
            for (since, until) in [(5, 5), (6, 5), (TOP + 1, 0), (u64::MAX, u64::MAX)] {
                assert_eq!(sum(&wallet, &a, since, until).await, usd(0));
                let empty = page(&wallet, &a, (since, until), None, 5).await;
                assert_eq!(
                    empty,
                    LedgerPage {
                        lines: vec![],
                        next: None
                    }
                );
            }
        });
    }

    #[test]
    fn times_beyond_the_database_range_are_handled_without_error() {
        block(async {
            let pool = pool().await;
            let wallet = at(&pool, 1);
            let a = account("a");
            fund(&wallet, &a, "c-a", 100).await;
            spend(&at(&pool, TOP), &a, "late", 10, 10).await;
            for (since, until, total) in [
                (0, u64::MAX, 10),
                (0, TOP + 1, 10),
                (0, TOP, 0),
                (TOP, u64::MAX, 10),
                (TOP + 1, u64::MAX, 0),
            ] {
                assert_eq!(sum(&wallet, &a, since, until).await, usd(total));
            }
            let after = |at: u64, id: u64| {
                let cursor = Some(LedgerCursor {
                    at: UnixMillis(at),
                    id,
                });
                let (wallet, a) = (&wallet, &a);
                async move { page(wallet, a, (0, u64::MAX), cursor, 10).await.lines }
            };
            assert_eq!(after(TOP + 1, 0).await.len(), 2);
            assert_eq!(after(TOP, u64::MAX).await.len(), 2);
            assert_eq!(after(1, u64::MAX).await, vec![credit_line(1, "c-a", 100)]);
            assert_eq!(after(1, 0).await, vec![]);
            assert_eq!(after(0, u64::MAX).await, vec![]);
        });
    }

    #[test]
    fn statement_reports_negative_available_and_over_hold_charge() {
        block(async {
            let pool = pool().await;
            let wallet = at(&pool, 1);
            let owner = account("neg-stmt");
            fund(&wallet, &owner, "c-neg", 100).await;
            spend(&at(&pool, 200), &owner, "over", 40, 150).await;
            assert_eq!(
                ok(wallet.account_balances(&owner, Currency::Usd).await),
                AccountBalances {
                    available: signed_usd(-50),
                    held: usd(0),
                }
            );
            assert_eq!(
                ok(wallet.balance(&owner, Currency::Usd).await),
                signed_usd(-50)
            );
            assert_eq!(sum(&wallet, &owner, 0, u64::MAX).await, usd(150));
            assert_eq!(
                all_lines(&wallet, &owner).await,
                vec![charge(200, "over", 150), credit_line(1, "c-neg", 100)]
            );
        });
    }
}
