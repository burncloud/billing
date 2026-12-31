//! Isolated Router lease and signed test receipt contract for the opt-in journal.
use super::{
    funds, millis, order, run, setup, ManualClock, PostgresWallet, RefundNotice, RefundOrder,
    RefundStatus, Store,
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::Arc;

const TEST_KEY: &[u8] = b"offline-fixture-only-no-provider-access";
const NOW: u64 = 1_800_000_000;
const SIGNED: &str = "signed";
type Mac256 = Hmac<Sha256>;

async fn writer() -> (Store, Store) {
    let w = setup().await;
    sqlx::raw_sql(include_str!("migrations/lease.sql"))
        .execute(&w.pool)
        .await
        .unwrap();
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .after_connect(move |conn, _| {
            let name = schema.clone();
            Box::pin(async move {
                sqlx::query(
                    "SELECT set_config('search_path',quote_ident($1),false),
                     set_config('application_name','b08-writer',false)",
                )
                .bind(name)
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect(&crate::testdb::database_url())
        .await
        .unwrap();
    (
        w,
        Arc::new(PostgresWallet::new(pool, ManualClock::new(millis(10)))),
    )
}

type Detail = (String, String, String, String, i64, String, Option<i64>);

async fn detail(w: &Store, account: &str, payment: &str, id: &str) -> Option<Detail> {
    sqlx::query_as(
        "SELECT payment_id,refund_id,currency,amount::text,opened_at,status,resolved_at
         FROM b08_customer_refund WHERE account=$1 AND payment_id=$2 AND refund_id=$3",
    )
    .bind(account)
    .bind(payment)
    .bind(id)
    .fetch_optional(&w.pool)
    .await
    .unwrap()
}

const ENVELOPE: &str = concat!(
    "id=evt_verified&merchant=demo-us&live=false&payment=pay_123&owner=alice&order=signed",
    "&credit=stripe-cs_test_123&currency=usd&cents=6000&refund=re_original&status=succeeded",
);

fn fields(body: &[u8]) -> Option<BTreeMap<&str, &str>> {
    let mut result = BTreeMap::new();
    for field in std::str::from_utf8(body).ok()?.split('&') {
        let (key, value) = field.split_once('=')?;
        if value.is_empty()
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || result.insert(key, value).is_some()
        {
            return None;
        }
    }
    (result.len() == 11).then_some(result)
}

fn tag(ts: u64, body: &[u8]) -> Mac256 {
    let mut key = Mac256::new_from_slice(TEST_KEY).unwrap();
    key.update(format!("{ts}.").as_bytes());
    key.update(body);
    key
}

fn signature(ts: u64, body: &[u8]) -> String {
    format!(
        "t={ts},v1={}",
        hex::encode(tag(ts, body).finalize().into_bytes())
    )
}

fn verified(o: &RefundOrder, body: &[u8], header: &str) -> Option<RefundNotice> {
    let (time, sig) = header.strip_prefix("t=")?.split_once(",v1=")?;
    let ts = time.parse::<u64>().ok()?;
    if ts.to_string() != time || ts.abs_diff(NOW) > 300 || sig.len() != 64 {
        return None;
    }
    tag(ts, body).verify_slice(&hex::decode(sig).ok()?).ok()?;
    let v = fields(body)?;
    let cents = v.get("cents")?.parse::<u64>().ok()?;
    if *v.get("live")? != "false"
        || *v.get("merchant")? != "demo-us"
        || *v.get("payment")? != o.payment
        || *v.get("owner")? != o.account.0
        || *v.get("order")? != o.id
        || *v.get("credit")? != o.credit.0
        || *v.get("currency")? != "usd"
        || *v.get("cents")? != cents.to_string()
        || o.amount.currency != kernel::model::Currency::Usd
        || cents.checked_mul(10_000_000)? != o.amount.minor_units
    {
        return None;
    }
    let status = match *v.get("status")? {
        "succeeded" => RefundStatus::Succeeded,
        "failed" => RefundStatus::Failed,
        _ => return None,
    };
    Some(RefundNotice {
        event_id: (*v.get("id")?).to_owned(),
        provider_ref: (*v.get("refund")?).to_owned(),
        status,
    })
}

async fn apply(w: &Store, o: &RefundOrder, body: &[u8], header: &str) -> Option<RefundStatus> {
    let n = verified(o, body, header)?;
    w.finish_refund(o, &n).await.ok()
}

async fn signed(w: &Store, o: &RefundOrder, v: &str) -> Option<RefundStatus> {
    let body = v.as_bytes();
    apply(w, o, body, &signature(NOW, body)).await
}

#[test]
fn stale_writer_cannot_post_or_append_an_event() {
    run(async {
        let (other, w) = writer().await;
        let o = order(SIGNED, 60);
        assert!(other.reserve_refund(&o).await.is_err());
        funds(&w, 100, 0, 0).await;
        assert_eq!(w.reserve_refund(&o).await.unwrap(), RefundStatus::Pending);
        assert!(signed(&other, &o, ENVELOPE).await.is_none());
        funds(&w, 40, 60, 2).await;
        sqlx::query("UPDATE relay_instance_lease SET expires_at=clock_timestamp()")
            .execute(&w.pool)
            .await
            .unwrap();
        assert!(signed(&w, &o, ENVELOPE).await.is_none());
        assert!(w.reserve_refund(&order("late", 2)).await.is_err());
        funds(&w, 40, 60, 2).await;
        sqlx::query(
            "UPDATE relay_instance_lease SET expires_at=clock_timestamp()+interval '5 minutes'",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        assert_eq!(
            signed(&w, &o, ENVELOPE).await,
            Some(RefundStatus::Succeeded)
        );
        let again = ENVELOPE.replace("evt_verified", "evt_second");
        assert!(signed(&other, &o, &again).await.is_none());
        assert_eq!(event_count(&w).await, 1);
        assert_eq!(signed(&w, &o, &again).await, Some(RefundStatus::Succeeded));
        assert_eq!(event_count(&w).await, 2);
        funds(&w, 40, 0, 4).await;
    });
}

async fn event_count(w: &Store) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM billing_refund_events")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[test]
fn lost_between_admission_and_commit_rolls_back_all_legs() {
    run(async {
        let (_, w) = writer().await;
        sqlx::raw_sql(
            "CREATE FUNCTION interrupt_write() RETURNS trigger LANGUAGE plpgsql AS $$
          BEGIN UPDATE relay_instance_lease SET app_name='new-holder'; RETURN NEW; END $$;
          CREATE TRIGGER fence_now AFTER INSERT ON billing_refund_entries
          FOR EACH ROW WHEN (NEW.terminal) EXECUTE FUNCTION interrupt_write();",
        )
        .execute(&w.pool)
        .await
        .unwrap();
        let o = order(SIGNED, 60);
        w.reserve_refund(&o).await.unwrap();
        let body = ENVELOPE.as_bytes();
        let n = verified(&o, body, &signature(NOW, body)).unwrap();
        let err = w.finish_refund(&o, &n).await.unwrap_err();
        let super::RefundError::Storage(sqlx::Error::Database(e)) = err else {
            panic!("missing commit guard")
        };
        assert_eq!(e.message(), "instance lease lost");
        assert_eq!(event_count(&w).await, 0);
        funds(&w, 40, 60, 2).await;
        assert_eq!(
            detail(&w, "alice", "pay_123", SIGNED).await.unwrap().5,
            "pending"
        );
    });
}

#[test]
fn authenticate_exact_bytes_terms_freshness_and_provider_scope() {
    run(async {
        let (_, w) = writer().await;
        let o = order(SIGNED, 60);
        let body = ENVELOPE.as_bytes();
        let modified = ENVELOPE.replace("evt_verified", "evt_second");
        let altered = modified.as_bytes();
        assert!(verified(&o, altered, &signature(NOW, altered)).is_some());
        let header =
            format!("t={NOW},v1=861588f84d5e562382afda7dda80cdf79d9ee17e2b3b5c72ae04321b05ab2606");
        assert!(verified(&o, body, &header).is_some());
        w.reserve_refund(&o).await.unwrap();
        assert!(apply(&w, &o, altered, &header).await.is_none());
        for h in [
            signature(NOW - 301, body),
            signature(NOW + 301, body),
            format!("{header},t={NOW}"),
            format!("{header},v1=00"),
            "t=0,v1=zz".into(),
        ] {
            assert!(apply(&w, &o, body, &h).await.is_none());
        }
        for (field, value) in [
            ("merchant=demo-us", "merchant=other"),
            ("live=false", "live=true"),
            ("payment=pay_123", "payment=pay_wrong"),
            ("owner=alice", "owner=bob"),
            ("order=signed", "order=another"),
            ("credit=stripe-cs_test_123", "credit=other"),
            ("currency=usd", "currency=cny"),
            ("cents=6000", "cents=6001"),
            ("cents=6000", "cents=06000"),
            ("cents=6000", "cents=18446744073709551615"),
            ("status=succeeded", "status=pending"),
            ("status=succeeded", "status=succeeded&unexpected=private"),
            ("owner=alice", "owner=bob&owner=alice"),
            ("owner=alice", "unexpected=private"),
            ("owner=alice", "owner="),
        ] {
            let bad = ENVELOPE.replace(field, value);
            assert_ne!(bad, ENVELOPE);
            assert!(signed(&w, &o, &bad).await.is_none(), "{field}");
        }
        assert_eq!(event_count(&w).await, 0);
        funds(&w, 40, 60, 2).await;
        assert_eq!(
            apply(&w, &o, body, &signature(NOW - 300, body)).await,
            Some(RefundStatus::Succeeded)
        );
        let conflict = ENVELOPE.replace("succeeded", "failed");
        assert!(signed(&w, &o, &conflict).await.is_none());
        funds(&w, 40, 0, 4).await;
    });
}

#[test]
fn signed_replay_and_customer_detail_are_scoped_and_idempotent() {
    run(async {
        let (_, w) = writer().await;
        let o = order(SIGNED, 60);
        w.reserve_refund(&o).await.unwrap();
        let mut expected: Detail = (
            "pay_123".into(),
            SIGNED.into(),
            "usd".into(),
            "60000000000".into(),
            10,
            "pending".into(),
            None,
        );
        let columns:Vec<String>=sqlx::query_scalar(
            "SELECT column_name::text FROM information_schema.columns WHERE table_schema=current_schema()
                AND table_name='b08_customer_refund' ORDER BY ordinal_position"
        ).fetch_all(&w.pool).await.unwrap();
        assert_eq!(
            columns,
            [
                "account",
                "payment_id",
                "refund_id",
                "currency",
                "amount",
                "opened_at",
                "status",
                "resolved_at"
            ]
        );
        assert_eq!(
            detail(&w, "alice", "pay_123", SIGNED).await,
            Some(expected.clone())
        );
        let mut tasks = vec![];
        for _ in 0..12 {
            let (worker, order) = (w.clone(), o.clone());
            tasks.push(tokio::spawn(async move {
                signed(&worker, &order, ENVELOPE).await
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap(), Some(RefundStatus::Succeeded));
        }
        expected.5 = "succeeded".into();
        expected.6 = Some(10);
        assert_eq!(detail(&w, "alice", "pay_123", SIGNED).await, Some(expected));
        for (owner, payment, id) in [
            ("bob", "pay_123", SIGNED),
            ("alice", "pay_other", SIGNED),
            ("alice", "pay_123", "other"),
        ] {
            assert_eq!(detail(&w, owner, payment, id).await, None);
        }
        assert_eq!(event_count(&w).await, 1);
        funds(&w, 40, 0, 4).await;
    });
}
