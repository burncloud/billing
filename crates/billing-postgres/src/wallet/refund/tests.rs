use super::{PostgresWallet, RefundError, RefundNotice, RefundOrder, RefundStatus};
use crate::testdb::{database_url, schema_pool};
use billing::ports::Wallet;
use billing_memory::fixtures::{account_id, credit_id, key_id, millis, request_id, usd};
use billing_memory::ManualClock;
use kernel::model::{Currency, Money};
use std::{future::Future, sync::Arc};

const UNIT: u64 = 1_000_000_000;
type Store = Arc<PostgresWallet<ManualClock>>;

fn run(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(test);
}
fn order(id: &str, n: u64) -> RefundOrder {
    RefundOrder {
        id: id.into(),
        account: account_id("alice"),
        credit: credit_id("stripe-cs_test_123"),
        payment: "pay_123".into(),
        amount: usd(n * UNIT),
        owner: "reviewer".into(),
        due_at: millis(4_000_000_000_000),
    }
}
fn notice(id: &str, status: RefundStatus) -> RefundNotice {
    RefundNotice {
        event_id: format!("evt_{id}"),
        provider_ref: format!("re_{id}"),
        status,
    }
}

async fn setup() -> Store {
    let pool = schema_pool(&database_url()).await;
    PostgresWallet::<ManualClock>::migrate(&pool).await.unwrap();
    assert!(PostgresWallet::<ManualClock>::install_refunds(&pool)
        .await
        .is_err());
    sqlx::raw_sql(
        "CREATE TABLE console_stripe_payments(id text PRIMARY KEY,account text,credit_id text UNIQUE,
           session_id text UNIQUE,status text,amount_nanos bigint,amount_cents bigint,credited_at bigint);
         CREATE TABLE console_stripe_events(event_id text PRIMARY KEY,payment_id text);
         INSERT INTO console_stripe_events VALUES ('evt_funding','pay_123');
         INSERT INTO console_stripe_payments VALUES
            ('pay_123','alice','stripe-cs_test_123','cs_test_123','credited',100000000000,10000,10);"
    ).execute(&pool).await.unwrap();
    let wallet = Arc::new(PostgresWallet::new(
        pool.clone(),
        ManualClock::new(millis(10)),
    ));
    let original = order("first", 100);
    wallet
        .open_account(&original.account, Currency::Usd)
        .await
        .unwrap();
    wallet
        .credit(&original.account, &original.credit, original.amount)
        .await
        .unwrap();
    for _ in 0..2 {
        PostgresWallet::<ManualClock>::install_refunds(&pool)
            .await
            .unwrap();
        PostgresWallet::<ManualClock>::migrate(&pool).await.unwrap();
    }
    wallet
}

async fn funds(w: &Store, free: i64, held: i64, entries: i64) {
    let totals: (i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT available/1000000000,held/1000000000,deposited/1000000000,
            (SELECT count(*) FROM billing_refund_entries),
            (SELECT sum(CASE WHEN direction='debit' THEN amount ELSE -amount END)::bigint
             FROM billing_wallet_journal),
            (SELECT count(*) FROM billing_refund_issues WHERE reason<>'overdue')
         FROM balances WHERE account='alice'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(totals, (free, held, 100, entries, 0, 0));
}

#[test]
fn original_ceiling_pending_and_exact_channel_replay() {
    run(async {
        let w = setup().await;
        let a = order("a", 60);
        let b = order("b", 30);
        let mut success = notice("a", RefundStatus::Succeeded);
        assert!(w.finish_refund(&a, &success).await.is_err());
        assert_eq!(w.reserve_refund(&a).await.unwrap(), RefundStatus::Pending);
        w.reserve_refund(&a).await.unwrap();
        funds(&w, 40, 60, 2).await;
        for _ in 0..2 {
            w.finish_refund(&a, &success).await.unwrap();
        }
        success.event_id = "evt_again".into();
        w.finish_refund(&a, &success).await.unwrap();
        assert_eq!(w.reserve_refund(&a).await.unwrap(), RefundStatus::Succeeded);
        assert!(w
            .finish_refund(&a, &notice("a", RefundStatus::Failed))
            .await
            .is_err());
        w.reserve_refund(&b).await.unwrap();
        assert!(w.finish_refund(&b, &success).await.is_err());
        let mut conflict = notice("b", RefundStatus::Failed);
        conflict.event_id = success.event_id;
        assert!(w.finish_refund(&b, &conflict).await.is_err());
        assert!(matches!(
            w.reserve_refund(&order("c", 20)).await,
            Err(RefundError::Limit)
        ));
        assert_eq!(
            w.refund_limit(&b.account, &b.credit, &b.payment)
                .await
                .unwrap(),
            usd(10 * UNIT)
        );
        funds(&w, 10, 30, 6).await;
        let hold = w
            .hold(
                &b.account,
                &request_id("usage"),
                &key_id("key"),
                None,
                usd(7 * UNIT + 1),
            )
            .await
            .unwrap();
        assert_eq!(
            w.refund_limit(&b.account, &b.credit, &b.payment)
                .await
                .unwrap(),
            usd(2_990_000_000)
        );
        w.release(&b.account, &request_id("usage"), &hold)
            .await
            .unwrap();
        let failure = notice("b", RefundStatus::Failed);
        for _ in 0..2 {
            w.finish_refund(&b, &failure).await.unwrap();
        }
        funds(&w, 40, 0, 8).await;
        for table in ["orders", "results", "events", "entries"] {
            let sql =
                sqlx::AssertSqlSafe(format!("UPDATE billing_refund_{table} SET refund_id='x'"));
            assert!(sqlx::query(sql).execute(&w.pool).await.is_err());
        }
    });
}

#[test]
fn concurrent_orders_share_a_credit_limit_and_replayed_notifications_move_money_once() {
    run(async {
        let w = setup().await;
        w.credit(&account_id("alice"), &credit_id("other"), usd(200 * UNIT))
            .await
            .unwrap();
        let mut tasks = Vec::new();
        for i in 0..12 {
            let wallet = w.clone();
            tasks.push(tokio::spawn(async move {
                let o = order(&format!("race{i}"), 20);
                (wallet.reserve_refund(&o).await, o)
            }));
        }
        let mut won = vec![];
        for task in tasks {
            match task.await.unwrap() {
                (Ok(RefundStatus::Pending), o) => won.push(o),
                (Err(RefundError::Limit), _) => (),
                _ => panic!("unexpected admission result"),
            }
        }
        assert_eq!(won.len(), 5);
        let mut retries = Vec::new();
        for o in won.into_iter().cycle().take(15) {
            let wallet = w.clone();
            retries.push(tokio::spawn(async move {
                wallet
                    .finish_refund(&o, &notice(&o.id, RefundStatus::Succeeded))
                    .await
            }));
        }
        for retry in retries {
            assert_eq!(retry.await.unwrap().unwrap(), RefundStatus::Succeeded);
        }
        let counts: (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT available,held,(SELECT count(*) FROM billing_refund_entries),
             (SELECT count(*) FROM billing_refund_results) FROM balances",
        )
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert_eq!(counts, (200_000_000_000, 0, 20, 5));
    });
}

#[test]
fn invalid_origin_conflicting_terms_and_storage_faults_fail_closed() {
    run(async {
        let w = setup().await;
        let mut a = order("term", 20);
        w.open_account(&account_id("bob"), Currency::Usd)
            .await
            .unwrap();
        for n in 0..6 {
            let mut bad = a.clone();
            match n {
                0 => bad.account = account_id("bob"),
                1 => bad.credit = credit_id("wrong"),
                2 => bad.payment = "wrong".into(),
                3 => bad.amount = Money::new(Currency::Cny, 20 * UNIT),
                4 => bad.amount = usd(1),
                _ => bad.due_at = millis(10),
            }
            assert!(w.reserve_refund(&bad).await.is_err());
        }
        funds(&w, 100, 0, 0).await;
        a.due_at = millis(11);
        w.reserve_refund(&a).await.unwrap();
        assert!(matches!(
            w.reserve_refund(&order("term", 15)).await,
            Err(RefundError::Conflict)
        ));
        let expired: bool = sqlx::query_scalar("SELECT overdue FROM billing_refund_status")
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert!(expired);
        sqlx::query(
            "ALTER TABLE billing_refund_entries ADD CONSTRAINT inject CHECK (NOT terminal)",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        assert!(w
            .finish_refund(&a, &notice("term", RefundStatus::Failed))
            .await
            .is_err());
        funds(&w, 80, 20, 2).await;
        sqlx::query("UPDATE console_stripe_payments SET status='failed'")
            .execute(&w.pool)
            .await
            .unwrap();
        assert!(w.reserve_refund(&order("next", 1)).await.is_err());
    });
}

mod evidence;
mod fx;
