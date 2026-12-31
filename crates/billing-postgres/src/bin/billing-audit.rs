//! The two-argument operator audit is read only. Scheduling is opt-in.
//! The scheduler keeps its own cursor and reports in a separate schema.
#[path = "billing-audit/schedule.rs"]
mod schedule;
use sqlx::{Connection, PgConnection};
use std::{
    io::{self, Write},
    process::ExitCode,
    time::Duration,
};

async fn audit_sql(db: &mut PgConnection) -> Result<sqlx::AssertSqlSafe<String>, ()> {
    let installed: bool = sqlx::query_scalar(
        "SELECT to_regclass('billing_refund_schema') IS NOT NULL
             OR to_regclass('billing_refund_orders') IS NOT NULL
             OR to_regclass('billing_refund_entries') IS NOT NULL",
    )
    .fetch_one(&mut *db)
    .await
    .map_err(|_| ())?;
    let source = if installed {
        let version: i32 = sqlx::query_scalar("SELECT version FROM billing_refund_schema")
            .fetch_one(db)
            .await
            .map_err(|_| ())?;
        if version != 1 {
            return Err(());
        }
        "WITH journal AS (TABLE billing_wallet_journal),
          refunds AS (TABLE billing_refund_status), problems AS (TABLE billing_refund_issues),"
    } else {
        "WITH journal AS (TABLE entries),
          refunds AS (SELECT account,currency,0::bigint AS amount,NULL::text AS status,
             NULL::text AS refund_id,NULL::bigint AS resolved_at FROM balances WHERE false),
          problems AS (SELECT NULL::text AS refund_id WHERE false),"
    };
    Ok(sqlx::AssertSqlSafe(format!("{source} {AUDIT_SQL}")))
}

const AUDIT_SQL: &str = r"-- Period figures use [from,until). Snapshot comparisons use *all* entries, so
-- postings after until are neither lost nor misreported as period discrepancies.
-- Funding and revenue do not carry an account id. Compare those legs by
-- reference, timestamp, currency and amount, including multiplicity.
limits AS (
    SELECT $1::bigint AS lo,$2::bigint AS hi,
           floor(extract(epoch FROM transaction_timestamp())*1000)::bigint AS now_ms
), events AS (
    SELECT e.*,CASE WHEN direction='credit' THEN amount::numeric ELSE -amount::numeric END AS signed,
           at>=lo AND at<hi AS inside,at<lo AS prior,at<hi AS closed
    FROM journal e CROSS JOIN limits
), keys AS (
    SELECT account,currency FROM balances UNION SELECT account_id,currency FROM journal WHERE account_id IS NOT NULL
    UNION SELECT account,currency FROM holds UNION SELECT account,currency FROM credits
), activity AS (
    SELECT account_id AS account,currency,
      sum(signed) FILTER(WHERE account_kind='available' AND prior) AS opening_available,
      sum(signed) FILTER(WHERE account_kind='held' AND prior) AS opening_held,
      sum(signed) FILTER(WHERE account_kind='available' AND inside) AS available_flow,
      sum(signed) FILTER(WHERE account_kind='held' AND inside) AS held_flow,
      sum(signed) FILTER(WHERE account_kind='available' AND closed) AS closing_available,
      sum(signed) FILTER(WHERE account_kind='held' AND closed) AS closing_held,
      sum(signed) FILTER(WHERE account_kind='available') AS net_available,
      sum(signed) FILTER(WHERE account_kind='held') AS net_held,
      sum(signed) FILTER(WHERE reference_kind='credit') AS credited
    FROM events WHERE account_id IS NOT NULL GROUP BY account_id,currency
), frozen AS (
    SELECT account,currency,sum(amount) AS open_amount,count(*) AS holds
    FROM holds WHERE state='open' GROUP BY account,currency
), refund_totals AS (
    SELECT account,currency,
        sum(amount) FILTER(WHERE status='pending') AS reserved,
        sum(amount) FILTER(WHERE status='succeeded' AND resolved_at>=lo AND resolved_at<hi) AS returned
    FROM refunds CROSS JOIN limits GROUP BY account,currency
), funding AS (
    SELECT account,currency,sum(amount) AS amount FROM credits GROUP BY account,currency
), wallets AS (
    SELECT k.account,k.currency,b.available IS NULL AS missing,
       coalesce(a.opening_available,0)::text AS opening_available,coalesce(a.opening_held,0)::text AS opening_held,
       coalesce(a.available_flow,0)::text AS available_flow,coalesce(a.held_flow,0)::text AS held_flow,
       coalesce(a.closing_available,0)::text AS closing_available,coalesce(a.closing_held,0)::text AS closing_held,
       coalesce(f.holds,0) AS open_holds,coalesce(f.open_amount,0)::text AS open_amount,
       (b.available-coalesce(a.net_available,0))::text AS available_difference,
       (b.held-coalesce(a.net_held,0))::text AS held_difference,
       coalesce(r.reserved,0)::text AS pending_refunds,coalesce(r.returned,0)::text AS completed_refunds,
       (b.held-coalesce(f.open_amount,0)-coalesce(r.reserved,0))::text AS reservation_difference,
       (b.deposited-coalesce(a.credited,0))::text AS deposit_difference,
       (b.deposited-coalesce(c.amount,0))::text AS source_difference
    FROM keys k LEFT JOIN balances b USING(account,currency) LEFT JOIN activity a USING(account,currency)
    LEFT JOIN refund_totals r USING(account,currency)
    LEFT JOIN frozen f USING(account,currency) LEFT JOIN funding c USING(account,currency)
), posting_groups AS (
    SELECT currency,reference_kind,reference,at,amount,
       sum(signed) AS imbalance, count(*) FILTER(WHERE direction='debit') AS debits,
       count(*) FILTER(WHERE direction='credit') AS credits
    FROM events GROUP BY currency,reference_kind,reference,at,amount
), mismatches AS (
    SELECT * FROM posting_groups WHERE imbalance<>0 OR debits<>credits
), summary AS (
    SELECT currency,coalesce(sum(amount) FILTER(WHERE direction='debit' AND inside),0)::text AS debit,
           coalesce(sum(amount) FILTER(WHERE direction='credit' AND inside),0)::text AS credit
    FROM events GROUP BY currency
), cumulative AS (
    -- Compare the same event-time prefix across snapshots. Entries are append-only,
    -- so even offsetting or zero-value late postings increase the count.
    SELECT edge,currency,direction,count(*) AS entries,sum(amount)::text AS amount
    FROM events CROSS JOIN LATERAL (VALUES ('opening',prior),('closing',closed)) b(edge,included)
    WHERE $4 AND included GROUP BY edge,currency,direction
), pending AS (
    SELECT h.account,h.request,h.currency,h.amount::text AS held,c.resolved_amount::text AS actual,
        CASE WHEN c.resolved_amount IS NULL THEN 'unresolved'
             WHEN h.currency='usd' AND b.available::numeric+h.amount-c.resolved_amount < -($3::bigint)::numeric
                 THEN 'overdraft'
             ELSE 'unposted' END AS reason
    FROM holds h LEFT JOIN balances b USING(account,currency)
    LEFT JOIN hold_settlement_contexts c ON c.account=h.account AND c.request=h.request
    WHERE h.state='open'
), outcome AS (
    SELECT NOT EXISTS(SELECT 1 FROM wallets WHERE missing OR available_difference<>'0'
        OR held_difference<>'0' OR reservation_difference<>'0' OR deposit_difference<>'0'
        OR source_difference<>'0')
        AND NOT EXISTS(SELECT FROM problems) AND NOT EXISTS(SELECT 1 FROM mismatches) AS ok
)
SELECT (jsonb_build_object('from_ms',lo,'until_ms',hi,'balanced',ok,
        'refund_issues',coalesce((SELECT jsonb_agg(i ORDER BY refund_id) FROM problems i),'[]'::jsonb),
        'refunds',coalesce((SELECT jsonb_agg(to_jsonb(r) || jsonb_build_object('amount',r.amount::text)
                        ORDER BY refund_id) FROM refunds r WHERE r.status='pending'
                          OR (r.resolved_at>=lo AND r.resolved_at<hi)),'[]'::jsonb),
        'pending',coalesce((SELECT jsonb_agg(p ORDER BY account,request) FROM pending p),'[]'::jsonb),
        'wallets',(SELECT jsonb_agg(w ORDER BY account,currency) FROM wallets w),
        'period',coalesce((SELECT jsonb_agg(s ORDER BY currency) FROM summary s),'[]'::jsonb),
        'unbalanced_groups',coalesce((SELECT jsonb_agg(m ORDER BY currency,reference_kind,reference,at,amount)
                                    FROM mismatches m),'[]'::jsonb))
        || CASE WHEN $4 THEN jsonb_build_object(
            'opening_totals',coalesce((SELECT jsonb_agg(to_jsonb(t)-'edge' ORDER BY currency,direction)
                                      FROM cumulative t WHERE edge='opening'),'[]'::jsonb),
            'closing_totals',coalesce((SELECT jsonb_agg(to_jsonb(t)-'edge' ORDER BY currency,direction)
                                      FROM cumulative t WHERE edge='closing'),'[]'::jsonb))
           ELSE '{}'::jsonb END)::text,ok
FROM limits CROSS JOIN outcome
WHERE hi<=now_ms AND EXISTS(SELECT 1 FROM wallets)
";

async fn report(from: i64, until: i64) -> Result<(String, bool), ()> {
    let url = std::env::var("DATABASE_URL").map_err(|_| ())?;
    let mut db = PgConnection::connect(&url).await.map_err(|_| ())?;
    let mut tx = db.begin().await.map_err(|_| ())?;
    for sql in [
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        "SET LOCAL statement_timeout='40s'",
        "SET LOCAL lock_timeout='3s'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.map_err(|_| ())?;
    }
    let data = sqlx::query_as(audit_sql(&mut tx).await?)
        .bind(from)
        .bind(until)
        .bind(i64::try_from(billing::model::DEFAULT_USD_OVERDRAFT_LIMIT).map_err(|_| ())?)
        .bind(false)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| ())?;
    tx.commit().await.map_err(|_| ())?;
    Ok(data)
}

fn run() -> Result<bool, ()> {
    let argv: Vec<_> = std::env::args().skip(1).collect();
    if argv
        .first()
        .is_some_and(|arg| arg.starts_with(|ch: char| ch.is_ascii_alphabetic()))
    {
        return schedule::run(&argv);
    }
    let mut interval = argv.iter();
    let from = interval.next().ok_or(())?.parse::<i64>().map_err(|_| ())?;
    let until = interval.next().ok_or(())?.parse::<i64>().map_err(|_| ())?;
    if interval.next().is_some() || from < 0 || from >= until {
        return Err(());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| ())?;
    let (text, ok) = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(50), report(from, until))
            .await
            .map_err(|_| ())?
    })?;
    output(&text)?;
    Ok(ok)
}

fn output(text: &str) -> Result<(), ()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{text}")
        .and_then(|()| out.flush())
        .map_err(|_| ())
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(()) => {
            eprintln!(
                "billing-audit: invalid operation, unavailable snapshot or unconfirmed transaction"
            );
            ExitCode::FAILURE
        }
    }
}
