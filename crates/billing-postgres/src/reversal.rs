//! B07 原钱包冲正。只在测试构建中创建隔离子账和合成指令。

use crate::testdb::{database_url, schema_pool};
use crate::PostgresWallet;
use billing::ports::Wallet;
use billing_memory::fixtures::{
    account_id, credit_id, key_id, millis, request_id, signed_usd, usd,
};
use billing_memory::{sample_basis, ManualClock};
use kernel::model::{ChannelId, Currency};
use sqlx::PgPool;

const ALICE: &str = "b07-test-alice";
const BOB: &str = "b07-test-bob";
const THREE: i64 = 3_000_000_000;
const REVERSE: &str = "SELECT b07_reverse($1,$2,$3,$4,$5)";

fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

async fn fixture() -> PgPool {
    let pool = schema_pool(&database_url()).await;
    PostgresWallet::<ManualClock>::migrate(&pool).await.unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass('b07_receipts') IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    sqlx::raw_sql(include_str!("reversal/migrations/reversal.sql"))
        .execute(&pool)
        .await
        .unwrap();
    let wallet = PostgresWallet::new(pool.clone(), ManualClock::new(millis(10)));
    let mut basis = sample_basis();
    basis.channel = ChannelId::new("b07-local".to_owned());
    for name in [ALICE, BOB] {
        let account = account_id(name);
        let request = request_id("shared");
        let key = key_id("key");
        wallet.open_account(&account, Currency::Usd).await.unwrap();
        wallet
            .credit(&account, &credit_id(name), usd(10_000_000_000))
            .await
            .unwrap();
        let hold = wallet
            .hold(&account, &request, &key, None, usd(5_000_000_000))
            .await
            .unwrap();
        wallet
            .settle(&account, &request, &hold, usd(3_000_000_000), &basis)
            .await
            .unwrap();
        wallet
            .hold(
                &account,
                &request_id("open"),
                &key,
                None,
                usd(1_000_000_000),
            )
            .await
            .unwrap();
    }
    approve(&pool, "first", ALICE, THREE).await;
    approve(&pool, "other", ALICE, THREE).await;
    pool
}

async fn approve(pool: &PgPool, ticket: &str, name: &str, amount: i64) {
    let done = sqlx::query(
        "INSERT INTO b07_approvals(ticket,account,request,currency,basis_id,amount,approver,reason)
         SELECT $1,account,request,currency,basis_id,$3,'test-finance','synthetic correction'
         FROM b07_sources WHERE account=$2",
    )
    .bind(ticket)
    .bind(name)
    .bind(amount)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(done.rows_affected(), 1);
}

async fn owner(pool: &PgPool, kind: &str, due: Option<i64>, proof: Option<&str>) {
    let done =
        sqlx::query("INSERT INTO b07_ownership SELECT basis_id,channel,$1,$2,$3 FROM b07_sources")
            .bind(kind)
            .bind(due)
            .bind(proof)
            .execute(pool)
            .await
            .unwrap();
    assert_eq!(done.rows_affected(), 2);
}

async fn reverse(pool: &PgPool, ticket: &str) -> Result<String, sqlx::Error> {
    sqlx::query_scalar(REVERSE)
        .bind(ticket)
        .bind(ALICE)
        .bind("shared")
        .bind("usd")
        .bind(THREE)
        .fetch_one(pool)
        .await
}

fn rejected(error: &sqlx::Error, expected: &str) {
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some(expected),
        "{error}"
    );
}

async fn originals(pool: &PgPool) -> String {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(
            (SELECT jsonb_agg(e ORDER BY id) FROM entries e),
            (SELECT jsonb_agg(h ORDER BY account,request) FROM holds h),
            (SELECT jsonb_agg(b ORDER BY id) FROM settlement_bases b),
            (SELECT jsonb_agg(c ORDER BY account) FROM credits c)
        )::text",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn check_funds(pool: &PgPool, reversed: i64) {
    let wallet = PostgresWallet::new(pool.clone(), ManualClock::new(millis(20)));
    let balance = wallet
        .account_balances(&account_id(ALICE), Currency::Usd)
        .await
        .unwrap();
    assert_eq!(balance.available, signed_usd(6_000_000_000 + reversed));
    assert_eq!(balance.held, usd(1_000_000_000));
    let funds: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT account,available,held,deposited FROM balances WHERE currency='usd' ORDER BY account",
    ).fetch_all(pool).await.unwrap();
    assert_eq!(
        funds,
        [
            (
                ALICE.to_owned(),
                6_000_000_000 + reversed,
                1_000_000_000,
                10_000_000_000
            ),
            (BOB.to_owned(), 6_000_000_000, 1_000_000_000, 10_000_000_000),
        ]
    );
    let audit: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM b07_drift),(SELECT count(*) FROM b07_issues),count(*),
           coalesce(sum(CASE direction WHEN 'debit' THEN amount ELSE -amount END),0)::bigint,
           coalesce(sum(amount) FILTER(WHERE direction='credit' AND account_id='b07-test-alice'),0)::bigint
         FROM b07_entries",
    ).fetch_one(pool).await.unwrap();
    assert_eq!(audit, (0, 0, 2 * i64::from(reversed > 0), 0, reversed));
}

#[test]
fn b07_once_per_source_even_with_two_concurrent_approvals() {
    run(async {
        let pool = fixture().await;
        owner(&pool, "self", Some(0), Some("fixture-proof")).await;
        let before = originals(&pool).await;
        check_funds(&pool, 0).await;
        let mut tasks = Vec::new();
        for ticket in ["first", "other"].into_iter().cycle().take(8) {
            let db = pool.clone();
            tasks.push(tokio::spawn(
                async move { (ticket, reverse(&db, ticket).await) },
            ));
        }
        let mut won = None;
        let (mut replays, mut conflicts) = (0, 0);
        for task in tasks {
            let (ticket, outcome) = task.await.unwrap();
            match outcome {
                Ok(result) if result == "applied" => assert!(won.replace(ticket).is_none()),
                Ok(result) => {
                    assert_eq!(result, "replayed");
                    replays += 1;
                }
                Err(error) => {
                    rejected(&error, "23505");
                    conflicts += 1;
                }
            }
        }
        assert_eq!((replays, conflicts), (3, 4));
        let ticket = won.unwrap();
        assert_eq!(reverse(&pool, ticket).await.unwrap(), "replayed");
        let linked: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT r.ticket,r.amount,s.charged FROM b07_receipts r
             JOIN b07_sources s USING(account,request,currency,basis_id,original_entry)
             WHERE r.account='b07-test-alice' AND r.request='shared'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(linked, [(ticket.to_owned(), THREE, THREE)]);
        for sql in [
            "UPDATE entries SET amount=0",
            "UPDATE b07_receipts SET amount=1",
            "UPDATE b07_entries SET amount=1",
            "UPDATE b07_ownership SET host_due=1",
            "UPDATE b07_approvals SET approver='different'",
        ] {
            rejected(&sqlx::query(sql).execute(&pool).await.unwrap_err(), "55000");
        }
        check_funds(&pool, THREE).await;
        assert_eq!(originals(&pool).await, before);
    });
}

#[test]
fn b07_approval_binds_account_currency_request_and_actual_charge() {
    run(async {
        let pool = fixture().await;
        owner(&pool, "self", Some(0), Some("fixture-proof")).await;
        for (account, request, currency, amount) in [
            (BOB, "shared", "usd", THREE),
            (ALICE, "shared", "cny", THREE),
            (ALICE, "open", "usd", THREE),
            (ALICE, "shared", "usd", 0),
            (ALICE, "shared", "usd", THREE - 1),
        ] {
            let error = sqlx::query_scalar::<_, String>(REVERSE)
                .bind("first")
                .bind(account)
                .bind(request)
                .bind(currency)
                .bind(amount)
                .fetch_one(&pool)
                .await
                .unwrap_err();
            rejected(&error, "22023");
        }
        approve(&pool, "excess", ALICE, THREE + 1).await;
        let error = sqlx::query(REVERSE)
            .bind("excess")
            .bind(ALICE)
            .bind("shared")
            .bind("usd")
            .bind(THREE + 1)
            .execute(&pool)
            .await
            .unwrap_err();
        rejected(&error, "23514");
        rejected(&reverse(&pool, "missing").await.unwrap_err(), "22023");
        check_funds(&pool, 0).await;
    });
}

#[test]
fn b07_unverified_ownership_and_host_obligations_block_reversal() {
    run(async {
        for (kind, due, proof) in [
            ("unknown", Some(0), Some("proof")),
            ("third_party", Some(0), Some("proof")),
            ("self", Some(1), Some("proof")),
            ("self", None, Some("proof")),
            ("self", Some(0), None),
        ] {
            let pool = fixture().await;
            rejected(&reverse(&pool, "first").await.unwrap_err(), "42501");
            owner(&pool, kind, due, proof).await;
            rejected(&reverse(&pool, "first").await.unwrap_err(), "42501");
            check_funds(&pool, 0).await;
            pool.close().await;
        }
    });
}

#[test]
fn b07_failed_balance_write_rolls_back_both_entries_and_receipt() {
    run(async {
        let pool = fixture().await;
        owner(&pool, "self", Some(0), Some("fixture-proof")).await;
        sqlx::query(
            "CREATE TRIGGER fail_balance BEFORE UPDATE ON balances
                     FOR EACH ROW EXECUTE FUNCTION burncloud_reject_ledger_mutation()",
        )
        .execute(&pool)
        .await
        .unwrap();
        rejected(&reverse(&pool, "first").await.unwrap_err(), "55000");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM b07_receipts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        check_funds(&pool, 0).await;
    });
}

#[test]
fn b07_one_partial_reversal_does_not_reopen_the_charge() {
    run(async {
        let pool = fixture().await;
        owner(&pool, "self", Some(0), Some("fixture-proof")).await;
        let partial = 1_000_000_001_i64;
        approve(&pool, "partial", ALICE, partial).await;
        for expected in ["applied", "replayed"] {
            let reply: String = sqlx::query_scalar(REVERSE)
                .bind("partial")
                .bind(ALICE)
                .bind("shared")
                .bind("usd")
                .bind(partial)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(reply, expected);
        }
        rejected(&reverse(&pool, "partial").await.unwrap_err(), "22023");
        rejected(&reverse(&pool, "other").await.unwrap_err(), "23505");
        check_funds(&pool, partial).await;
    });
}

#[test]
fn b07_ambiguous_original_revenue_and_cross_account_basis_are_rejected() {
    run(async {
        let pool = fixture().await;
        owner(&pool, "self", Some(0), Some("fixture-proof")).await;
        sqlx::query(
            "INSERT INTO b07_approvals(ticket,account,request,currency,basis_id,amount,approver,reason)
             SELECT 'wrong','b07-test-alice',request,currency,basis_id,charged,'finance','test'
             FROM b07_sources WHERE account='b07-test-bob'",
        ).execute(&pool).await.unwrap();
        rejected(&reverse(&pool, "wrong").await.unwrap_err(), "23514");
        sqlx::query(
            "INSERT INTO entries(reference,reference_kind,account_kind,account_id,entry_key,
                                 direction,currency,amount,at,basis_id)
             SELECT reference,reference_kind,account_kind,account_id,entry_key,direction,currency,amount,at,basis_id
             FROM entries WHERE id=(SELECT original_entry FROM b07_sources WHERE account='b07-test-alice')",
        ).execute(&pool).await.unwrap();
        rejected(&reverse(&pool, "first").await.unwrap_err(), "23514");
        check_funds(&pool, 0).await;
    });
}
