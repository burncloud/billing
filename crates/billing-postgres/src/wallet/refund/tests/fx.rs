//! B08 and B10 CNY simulation with original-currency journals and a real USD control.
use super::{account_id, funds, key_id, order, request_id, run, setup, usd, Store, Wallet, UNIT};
use billing_memory::sample_basis;
use sqlx::PgPool;

async fn install(w: &Store) {
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass('fx_gate') IS NULL")
            .fetch_one(&w.pool)
            .await
            .unwrap()
    );
    sqlx::raw_sql(include_str!("migrations/fx.sql"))
        .execute(&w.pool)
        .await
        .unwrap();
}

async fn gate(pool: &PgPool, enabled: bool) {
    let sql = if enabled {
        "INSERT INTO fx_gate VALUES(12,true,'upgrade')"
    } else {
        "INSERT INTO fx_gate VALUES(18,false,'rollback')"
    };
    sqlx::query(sql).execute(pool).await.unwrap();
}

async fn post(
    pool: &PgPool,
    item: &str,
    action: &str,
    fen: i64,
    time: i64,
    rate: Option<&str>,
    net: Option<i64>,
) -> bool {
    sqlx::query_scalar("SELECT fx_post('origin',$1,$2,$3,$4,$5,$6)")
        .bind(item)
        .bind(action)
        .bind(fen)
        .bind(time)
        .bind(rate)
        .bind(net)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn cny(pool: &PgPool, expected: [i64; 5]) {
    let actual: Vec<i64> = sqlx::query_scalar(
        "SELECT ARRAY[available,held,spent,pending,refunded] FROM fx_balances
         WHERE currency='cny' AND fen=10000 AND payment='origin'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.iter().sum::<i64>(), 10000);
    let balanced: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM fx_actions a LEFT JOIN fx_legs USING(payment,ref,action)
            GROUP BY payment,ref,action HAVING count(delta)<2 OR sum(delta)<>0)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(balanced);
}

#[test]
fn cny_refund_cap_counts_in_flight_and_replayed_receipts_once() {
    run(async {
        let w = setup().await;
        install(&w).await;
        let p = &w.pool;
        assert!(post(p, "paid", "reserve", 6000, 12, None, None).await);
        for _ in 0..2 {
            assert!(post(p, "paid", "returned", 6000, 13, Some("q1"), Some(833)).await);
        }
        assert!(!post(p, "paid", "returned", 6000, 13, Some("q1"), Some(832)).await);
        assert!(post(p, "pending", "reserve", 3000, 14, None, None).await);
        assert!(!post(p, "more", "reserve", 2000, 15, None, None).await);
        assert!(!post(p, "more", "reserve", 1001, 15, None, None).await);
        cny(p, [1000, 0, 0, 3000, 6000]).await;
        let mut tasks = Vec::new();
        for item in ["last-a", "last-b"] {
            let pool = p.clone();
            tasks.push(tokio::spawn(async move {
                post(&pool, item, "reserve", 1000, 16, None, None).await
            }));
        }
        let mut winners = 0;
        for task in tasks {
            winners += u8::from(task.await.unwrap());
        }
        assert_eq!(winners, 1);
        cny(p, [0, 0, 0, 4000, 6000]).await;
    });
}

#[test]
fn expired_or_future_quote_stops_only_new_purchases() {
    run(async {
        let w = setup().await;
        install(&w).await;
        let p = &w.pool;
        gate(p, true).await;
        assert!(post(p, "old", "start", 1800, 19, Some("q1"), None).await);
        for (time, quote) in [(19, "q2"), (20, "q1"), (20, "missing")] {
            assert!(!post(p, "new", "start", 3000, time, Some(quote), None).await);
        }
        cny(p, [8200, 1800, 0, 0, 0]).await;
        assert!(post(p, "new", "start", 3000, 20, Some("q2"), None).await);
        assert!(!post(p, "old", "stop", 1801, 21, None, None).await);
        assert!(post(p, "old", "stop", 1000, 51, None, None).await);
        assert!(!post(p, "too-much", "reserve", 6001, 52, None, None).await);
        cny(p, [6000, 3000, 1000, 0, 0]).await;
        let quotes: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(
            "SELECT id,source,observed,expires,fen_per_usd FROM fx_quotes ORDER BY observed",
        )
        .fetch_all(p)
        .await
        .unwrap();
        assert_eq!(
            quotes,
            vec![
                ("q1".into(), "local-fixture".into(), 10, 20, 720),
                ("q2".into(), "local-fixture".into(), 20, 50, 750)
            ]
        );
    });
}

#[test]
fn changing_rates_separate_fx_from_unmatched_channel_cash() {
    run(async {
        let w = setup().await;
        install(&w).await;
        let p = &w.pool;
        assert!(post(p, "r", "reserve", 5400, 15, None, None).await);
        assert!(!post(p, "r", "returned", 5399, 21, Some("q2"), Some(718)).await);
        assert!(!post(p, "r", "returned", 5400, 21, Some("q1"), Some(718)).await);
        cny(p, [4600, 0, 0, 5400, 0]).await;
        assert!(post(p, "r", "returned", 5400, 21, Some("q2"), Some(718)).await);
        let row: Vec<i64> = sqlx::query_scalar(
            "SELECT ARRAY[fen,book,expected,fx_cents,net_cents,unmatched_cents]
             FROM fx_reconciliation WHERE payment='origin' AND ref='r' AND account='alice'
             AND currency='cny' AND original_quote='q1' AND quote='q2'",
        )
        .fetch_one(p)
        .await
        .unwrap();
        assert_eq!(row, [5400, 750, 720, -30, 718, 2]);
        cny(p, [4600, 0, 0, 0, 5400]).await;
        funds(&w, 100, 0, 0).await;
    });
}

async fn usd_history(w: &Store) {
    sqlx::raw_sql(
        "CREATE TABLE usd_evidence(phase text PRIMARY KEY, snapshot jsonb NOT NULL);
         CREATE TRIGGER keep_history BEFORE UPDATE OR DELETE OR TRUNCATE ON usd_evidence
            FOR EACH STATEMENT EXECUTE FUNCTION burncloud_reject_ledger_mutation();",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let a = account_id("alice");
    let req = request_id("historical");
    let key = key_id("key");
    let hold = w.hold(&a, &req, &key, None, usd(5 * UNIT)).await.unwrap();
    w.settle(&a, &req, &hold, usd(3 * UNIT), &sample_basis())
        .await
        .unwrap();
    w.hold(&a, &request_id("inflight"), &key, None, usd(7 * UNIT))
        .await
        .unwrap();
    w.reserve_refund(&order("usd-pending", 12)).await.unwrap();
}

async fn usd_snapshot(w: &Store, phase: &str) -> String {
    funds(w, 78, 19, 2).await;
    sqlx::query_scalar(
        "INSERT INTO usd_evidence SELECT $1, jsonb_build_array(
           (SELECT jsonb_agg(b) FROM balances b),
           (SELECT jsonb_agg(h ORDER BY request) FROM holds h),
           (SELECT jsonb_agg(r) FROM billing_refund_status r),
           (SELECT jsonb_agg(b) FROM settlement_bases b),
           (SELECT jsonb_agg(j ORDER BY to_jsonb(j)) FROM billing_wallet_journal j)
         )
         WHERE (SELECT count(*) FROM balances)=1
           AND EXISTS(SELECT FROM holds WHERE request='inflight' AND state='open' AND amount=7000000000)
           AND EXISTS(SELECT FROM billing_refund_status WHERE status='pending' AND amount=12000000000)
           AND EXISTS(SELECT FROM entries WHERE account_kind='revenue' AND amount=3000000000)
         RETURNING snapshot::text",
    )
    .bind(phase)
    .fetch_one(&w.pool)
    .await
    .unwrap()
}

#[test]
fn rollback_preserves_usd_in_flight_and_services_old_cny_orders() {
    run(async {
        let w = setup().await;
        usd_history(&w).await;
        let before = usd_snapshot(&w, "baseline").await;
        install(&w).await;
        let p = &w.pool;
        assert!(!post(p, "old", "start", 7200, 11, Some("q1"), None).await);
        gate(p, true).await;
        assert!(post(p, "old", "start", 7200, 13, Some("q1"), None).await);
        cny(p, [2800, 7200, 0, 0, 0]).await;
        assert_eq!(usd_snapshot(&w, "upgrade").await, before);
        gate(p, false).await;
        assert!(!post(p, "new", "start", 500, 19, Some("q1"), None).await);
        assert!(!post(p, "new", "start", 500, 21, Some("q2"), None).await);
        cny(p, [2800, 7200, 0, 0, 0]).await;
        assert_eq!(usd_snapshot(&w, "rollback").await, before);
        for _ in 0..2 {
            assert!(post(p, "old", "stop", 1800, 22, None, None).await);
        }
        assert!(!post(p, "old", "stop", 1801, 22, None, None).await);
        cny(p, [8200, 0, 1800, 0, 0]).await;
        assert!(post(p, "refund", "reserve", 5400, 23, None, None).await);
        assert!(post(p, "refund", "returned", 5400, 24, Some("q2"), Some(718)).await);
        cny(p, [2800, 0, 1800, 0, 5400]).await;
        let history: Vec<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT action,a.fen,quote FROM fx_actions a JOIN fx_payments USING(payment)
            WHERE account='alice' AND currency='cny' AND ref='old' ORDER BY at",
        )
        .fetch_all(p)
        .await
        .unwrap();
        assert_eq!(
            history,
            vec![
                ("start".into(), 7200, Some("q1".into())),
                ("stop".into(), 1800, None)
            ]
        );
        let records: Vec<(i64, bool, String)> =
            sqlx::query_as("SELECT at,enabled,reason FROM fx_gate ORDER BY at")
                .fetch_all(p)
                .await
                .unwrap();
        assert_eq!(
            records,
            vec![
                (10, false, "baseline".into()),
                (12, true, "upgrade".into()),
                (18, false, "rollback".into())
            ]
        );
        assert_eq!(usd_snapshot(&w, "fulfilled").await, before);
    });
}
