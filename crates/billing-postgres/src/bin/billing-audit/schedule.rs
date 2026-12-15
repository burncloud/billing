//! Opt-in periodic reconciliation. All control writes target an isolated schema.
//! A worker locks one cursor for one completed interval. A missing or failed
//! snapshot leaves the cursor in place. Operators never edit wallet entries here.
use sqlx::{Connection, PgConnection};
use std::time::Duration;

const SCHEMA: &str = r"
CREATE SCHEMA IF NOT EXISTS burncloud_reconciliation;
CREATE TABLE IF NOT EXISTS burncloud_reconciliation.schedule(
    source name PRIMARY KEY, wallet oid NOT NULL,
    start_ms bigint NOT NULL CHECK(start_ms>=0),
    duration_ms bigint NOT NULL CHECK(duration_ms>=1000),
    next_ms bigint NOT NULL CHECK(next_ms>=start_ms));
CREATE TABLE IF NOT EXISTS burncloud_reconciliation.runs(
    source name NOT NULL REFERENCES burncloud_reconciliation.schedule(source),
    lo bigint NOT NULL, hi bigint NOT NULL CHECK(hi>lo),
    PRIMARY KEY(source,lo),
    snapshot jsonb NOT NULL, observed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    state text NOT NULL CHECK(state IN ('balanced','open','claimed','resolved')),
    owner name, ticket text, claimed_at timestamptz, closed_at timestamptz, recheck jsonb,
    CHECK((state IN ('claimed','resolved'))=(owner IS NOT NULL AND ticket IS NOT NULL AND claimed_at IS NOT NULL)),
    CHECK((state='resolved')=(closed_at IS NOT NULL AND recheck IS NOT NULL)));
";

const SCHEDULE: &str = r"
INSERT INTO burncloud_reconciliation.schedule(source,wallet,start_ms,duration_ms,next_ms)
VALUES(current_schema(),'balances'::regclass::oid,$1,$2,$1)
ON CONFLICT(source) DO NOTHING";

const CURSOR: &str = r"
SELECT next_ms,duration_ms,floor(extract(epoch FROM transaction_timestamp())*1000)::bigint
FROM burncloud_reconciliation.schedule
WHERE source=current_schema() AND wallet='balances'::regclass::oid FOR UPDATE";

const CLAIM: &str = r"
UPDATE burncloud_reconciliation.runs
SET owner=session_user,ticket=$2,state='claimed',claimed_at=clock_timestamp()
WHERE source=current_schema() AND lo=$1 AND state='open'";

const CLOSE: &str = r"
UPDATE burncloud_reconciliation.runs
SET recheck=$3::jsonb,state='resolved',closed_at=clock_timestamp()
WHERE source=current_schema() AND lo=$1 AND state='claimed' AND owner=session_user AND ticket=$2";

const SAVE: &str = r"
INSERT INTO burncloud_reconciliation.runs(source,lo,hi,snapshot,state)
VALUES(current_schema(),$1,$2,$3::jsonb,CASE WHEN $4 THEN 'balanced' ELSE 'open' END)";

const ISSUES: &str = r"
SELECT coalesce(jsonb_agg(item ORDER BY item.lo),'[]'::jsonb)::text FROM (
    SELECT lo,hi,state,observed_at,owner,ticket,claimed_at
    FROM burncloud_reconciliation.runs WHERE source=current_schema() AND state IN ('open','claimed')
    AND lo >= $1 ORDER BY lo LIMIT 100
) item";

enum Action {
    Init(i64, i64),
    Tick,
    Watch,
    List(i64),
    Show(i64),
    Claim(i64, String),
    Resolve(i64, String),
}

fn number(arg: &str) -> Result<i64, ()> {
    arg.parse().ok().filter(|v: &i64| *v >= 0).ok_or(())
}

fn parse(args: &[String]) -> Result<Action, ()> {
    match args {
        [op, start, duration] if op == "schedule" => {
            let (lo, ms) = (number(start)?, number(duration)?);
            if ms < 1000 || lo.checked_add(ms).is_none() {
                return Err(());
            }
            Ok(Action::Init(lo, ms))
        }
        [op] if op == "tick" => Ok(Action::Tick),
        [op] if op == "watch" => Ok(Action::Watch),
        [op] if op == "issues" => Ok(Action::List(0)),
        [op, from] if op == "issues" => Ok(Action::List(number(from)?)),
        [op, from] if op == "show" => Ok(Action::Show(number(from)?)),
        [op, from, ticket]
            if (op == "claim" || op == "resolve")
                && (1..=96).contains(&ticket.len())
                && ticket
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) =>
        {
            let at = number(from)?;
            Ok(if op == "claim" {
                Action::Claim(at, ticket.clone())
            } else {
                Action::Resolve(at, ticket.clone())
            })
        }
        _ => Err(()),
    }
}

async fn snapshot(db: &mut PgConnection, lo: i64, hi: i64) -> Result<(String, bool), ()> {
    sqlx::query_as(super::AUDIT_SQL)
        .bind(lo)
        .bind(hi)
        .bind(i64::try_from(billing::model::DEFAULT_USD_OVERDRAFT_LIMIT).map_err(|_| ())?)
        .fetch_one(db)
        .await
        .map_err(|_| ())
}

fn changed(n: u64) -> Result<(), ()> {
    if n == 1 {
        Ok(())
    } else {
        Err(())
    }
}

async fn execute(action: &Action, db: &mut PgConnection) -> Result<(String, bool), ()> {
    if let Action::Init(start, ms) = *action {
        sqlx::raw_sql(SCHEMA)
            .execute(&mut *db)
            .await
            .map_err(|_| ())?;
        sqlx::query(SCHEDULE)
            .bind(start)
            .bind(ms)
            .execute(&mut *db)
            .await
            .map_err(|_| ())?;
        let actual:(i64,i64)=sqlx::query_as("SELECT start_ms,duration_ms FROM burncloud_reconciliation.schedule WHERE source=current_schema() AND wallet='balances'::regclass::oid")
            .fetch_one(&mut *db).await.map_err(|_|())?;
        if actual != (start, ms) {
            return Err(());
        }
        return Ok((r#"{"scheduled":true}"#.into(), true));
    }
    let (lo, ms, now): (i64, i64, i64) = sqlx::query_as(CURSOR)
        .fetch_one(&mut *db)
        .await
        .map_err(|_| ())?;
    match action {
        Action::Tick | Action::Watch => {
            let hi = lo.checked_add(ms).ok_or(())?;
            if hi > now {
                return Ok((String::new(), true));
            }
            let (text, ok) = snapshot(db, lo, hi).await?;
            sqlx::query(SAVE)
                .bind(lo)
                .bind(hi)
                .bind(text)
                .bind(ok)
                .execute(&mut *db)
                .await
                .map_err(|_| ())?;
            changed(sqlx::query("UPDATE burncloud_reconciliation.schedule SET next_ms=$1 WHERE source=current_schema() AND next_ms=$2")
                .bind(hi).bind(lo).execute(&mut *db).await.map_err(|_|())?.rows_affected())?;
            Ok((
                format!(r#"{{"from_ms":{lo},"until_ms":{hi},"balanced":{ok}}}"#),
                ok,
            ))
        }
        Action::List(start) => {
            let text = sqlx::query_scalar(ISSUES)
                .bind(start)
                .fetch_one(db)
                .await
                .map_err(|_| ())?;
            Ok((text, true))
        }
        Action::Show(at) => {
            let text=sqlx::query_scalar("SELECT to_jsonb(r)::text FROM burncloud_reconciliation.runs r WHERE source=current_schema() AND lo=$1")
                .bind(at).fetch_one(db).await.map_err(|_|())?;
            Ok((text, true))
        }
        Action::Claim(at, ticket) => {
            changed(
                sqlx::query(CLAIM)
                    .bind(at)
                    .bind(ticket)
                    .execute(db)
                    .await
                    .map_err(|_| ())?
                    .rows_affected(),
            )?;
            Ok((r#"{"claimed":true}"#.into(), true))
        }
        Action::Resolve(at, ticket) => {
            let hi:i64=sqlx::query_scalar("SELECT hi FROM burncloud_reconciliation.runs WHERE source=current_schema() AND lo=$1 AND state='claimed' AND owner=session_user AND ticket=$2 FOR UPDATE")
                .bind(at).bind(ticket).fetch_one(&mut *db).await.map_err(|_|())?;
            let (text, ok) = snapshot(db, *at, hi).await?;
            if !ok {
                return Ok((r#"{"resolved":false}"#.into(), false));
            }
            changed(
                sqlx::query(CLOSE)
                    .bind(at)
                    .bind(ticket)
                    .bind(text)
                    .execute(db)
                    .await
                    .map_err(|_| ())?
                    .rows_affected(),
            )?;
            Ok((r#"{"resolved":true}"#.into(), true))
        }
        Action::Init(..) => Err(()),
    }
}

async fn step(action: &Action) -> Result<(String, bool), ()> {
    let url = std::env::var("DATABASE_URL").map_err(|_| ())?;
    let mut db = PgConnection::connect(&url).await.map_err(|_| ())?;
    let mut tx = db.begin().await.map_err(|_| ())?;
    for sql in [
        "SET LOCAL statement_timeout='40s'",
        "SET LOCAL lock_timeout='3s'",
    ] {
        sqlx::query(sql).execute(&mut *tx).await.map_err(|_| ())?;
    }
    let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| ())?;
    if schema == "burncloud_reconciliation" || schema.starts_with("pg_") {
        return Err(());
    }
    sqlx::query("SELECT set_config('search_path',quote_ident($1),true)")
        .bind(&schema)
        .execute(&mut *tx)
        .await
        .map_err(|_| ())?;
    let result = execute(action, &mut tx).await?;
    tx.commit().await.map_err(|_| ())?;
    Ok(result)
}

pub(super) fn run(args: &[String]) -> Result<bool, ()> {
    let action = parse(args)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| ())?;
    rt.block_on(async {
        let mut failures = 0_u8;
        loop {
            let (text, ok) =
                match tokio::time::timeout(Duration::from_secs(50), step(&action)).await {
                    Ok(Ok(done)) => {
                        failures = 0;
                        done
                    }
                    _ if matches!(action, Action::Watch) && failures < 3 => {
                        failures += 1;
                        eprintln!(
                            "billing-audit: no confirmed scan. Retrying from the durable cursor."
                        );
                        tokio::time::sleep(Duration::from_secs(1 << failures)).await;
                        continue;
                    }
                    _ => return Err(()),
                };
            if !text.is_empty() {
                super::output(&text)?;
            }
            if !matches!(action, Action::Watch) {
                if text.is_empty() {
                    super::output(r#"{"due":false}"#)?;
                }
                return Ok(ok);
            }
            if text.is_empty() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{parse, Action};

    #[test]
    fn schedule_limits_and_exact_commands() {
        for args in [
            "schedule -1 1000",
            "schedule 0 0",
            "schedule 0 999",
            "schedule 9223372036854775807 1000",
            "watch now",
            "tick one",
            "resolve 42 bad/ticket",
            "claim 0 -@",
        ] {
            assert!(parse(
                &args
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            )
            .is_err());
        }
        assert!(matches!(
            parse(&["schedule".into(), "0".into(), "1000".into()]),
            Ok(Action::Init(0, 1000))
        ));
    }
}
