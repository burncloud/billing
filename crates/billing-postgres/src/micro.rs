//! T06 微额计价和钱包联验。用固定的可信用量向量，分词器另测。

use crate::testdb::{database_url, schema_pool};
use crate::{AccountBalances, PostgresWallet};
use billing::errors::{BillingRejection, WalletError};
use billing::model::{TokenPrices, TokenUsage};
use billing::ports::{Pricing, Wallet};
use billing_domain::{ModelPrice, NanosPerMillionTokens as Rate};
use billing_memory::fixtures::{
    account_id, credit_id, key_id, millis, request_id, signed_usd, usd,
};
use billing_memory::{sample_basis, ManualClock};
use kernel::model::Currency;
use sqlx::{postgres::PgConnectOptions, PgPool};

fn run(test: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}

#[test]
fn t06_micro_sample() {
    run(async {
        exercise(&schema_pool(&database_url()).await, 3, 600_000).await;
    });
}

#[test]
#[ignore = "requires an isolated PostgreSQL 17 cluster, see README"]
fn t06_micro_ten_thousand() {
    run(async {
        let dir = std::fs::canonicalize(std::env::var("T06_PG_DIR").unwrap()).unwrap();
        assert!(dir.starts_with("/dev/shm") || dir.starts_with("/tmp"));
        let options = PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .hostaddr(std::net::Ipv4Addr::LOCALHOST)
            .port(56498)
            .database("postgres");
        let admin = PgPool::connect_with(options.clone()).await.unwrap();
        let local: bool = sqlx::query_scalar(
            "SELECT inet_server_addr() = '127.0.0.1' AND current_setting('listen_addresses') = '127.0.0.1'
              AND current_setting('data_directory') = $1
              AND current_setting('server_version_num')::int BETWEEN 170000 AND 179999",
        )
        .bind(dir.join("db").to_str().unwrap())
        .fetch_one(&admin)
        .await
        .unwrap();
        assert!(local);
        sqlx::query("CREATE DATABASE burncloud_t06_micro TEMPLATE template0")
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
        let pool = PgPool::connect_with(options.database("burncloud_t06_micro"))
            .await
            .unwrap();
        exercise(&pool, 10_000, 2_000_000_000).await;
    });
}

async fn exercise(pool: &PgPool, requests: i64, expected: i64) {
    PostgresWallet::<ManualClock>::migrate(pool).await.unwrap();
    let wallet = PostgresWallet::new(pool.clone(), ManualClock::new(millis(10)));
    let account = account_id("micro");
    let key = key_id("test-key");
    wallet.open_account(&account, Currency::Usd).await.unwrap();
    wallet
        .credit(&account, &credit_id("fixture"), usd(3_000_000_000))
        .await
        .unwrap();
    let start = wallet
        .account_balances(&account, Currency::Usd)
        .await
        .unwrap();
    assert_eq!(
        start,
        AccountBalances {
            available: signed_usd(3_000_000_000),
            held: usd(0)
        }
    );

    let mut basis = sample_basis();
    basis.selling = TokenPrices::new(usd(100_000_000), usd(0), usd(200_000_000));
    let price = ModelPrice::new(
        Currency::Usd,
        Rate::new(basis.selling.input.minor_units),
        Rate::new(0),
        Rate::new(basis.selling.output.minor_units),
    )
    .unwrap();
    for index in 1..=requests {
        let request = request_id(&format!("t06-{index}"));
        let amount = price.price(&TokenUsage::new(1_000, 0, 500)).unwrap();
        assert_eq!(amount, usd(200_000));
        let hold = wallet
            .hold(&account, &request, &key, None, amount)
            .await
            .unwrap();
        let frozen = wallet
            .account_balances(&account, Currency::Usd)
            .await
            .unwrap();
        assert_eq!(frozen.held, amount);
        assert_eq!(
            frozen.available,
            signed_usd(3_000_000_000 - index * 200_000)
        );
        wallet
            .settle(&account, &request, &hold, amount, &basis)
            .await
            .unwrap();
        if index == requests {
            assert!(matches!(
                wallet.hold(&account, &request, &key, None, amount).await,
                Err(WalletError::Rejected(BillingRejection::DuplicateRequest))
            ));
            assert!(matches!(
                wallet
                    .settle(&account, &request, &hold, amount, &basis)
                    .await,
                Err(WalletError::Rejected(BillingRejection::AlreadySettled))
            ));
        }
    }
    let end = wallet
        .account_balances(&account, Currency::Usd)
        .await
        .unwrap();
    assert_eq!(end.held, usd(0));
    assert_eq!(
        end.available,
        signed_usd(start.available.minor_units - expected)
    );
    verify_ledger(pool, requests, expected).await;
    eprintln!("T06 {requests} requests, start={start:?}, end={end:?}");
}

async fn verify_ledger(pool: &PgPool, requests: i64, expected: i64) {
    let holds: (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT hold_token) FILTER (
           WHERE account='micro' AND hold_key='test-key' AND state='settled'
             AND currency='usd' AND amount=200000), sum(amount)::bigint FROM holds",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(holds, (requests, requests, expected));
    let totals: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), sum(amount) FILTER (WHERE account_kind='revenue')::bigint,
           sum(CASE WHEN direction='credit' THEN amount ELSE -amount END)::bigint,
           (SELECT count(*) FROM settlement_bases)
         FROM entries",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(totals, (4 * requests + 2, expected, 0, requests));
    let verified: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (
           SELECT reference FROM entries e JOIN holds h ON h.request=e.reference
           LEFT JOIN settlement_bases b ON e.basis_id=b.id
           WHERE e.reference_kind='request' AND e.entry_key=h.hold_key
             AND e.currency=h.currency AND e.amount=h.amount
             AND (e.account_id=h.account OR e.account_kind='revenue')
           GROUP BY reference HAVING count(*)=4
             AND count(*) FILTER (WHERE account_kind='available' AND direction='debit' AND basis_id IS NULL)=1
             AND count(*) FILTER (WHERE account_kind='held' AND direction='credit' AND basis_id IS NULL)=1
             AND count(*) FILTER (WHERE account_kind='held' AND direction='debit' AND basis_id IS NOT NULL)=1
             AND count(*) FILTER (WHERE account_kind='revenue' AND direction='credit'
                 AND selling_input=100000000 AND selling_cached_input=0 AND selling_output=200000000)=1
             AND count(DISTINCT basis_id)=1
         ) AS reconciled",
    ).fetch_one(pool).await.unwrap();
    assert_eq!(verified, requests);
    eprintln!(
        "T06 verified={verified}, entries={}, revenue_nanos={}, imbalance_nanos={}, bases={}",
        totals.0, totals.1, totals.2, totals.3
    );
}
