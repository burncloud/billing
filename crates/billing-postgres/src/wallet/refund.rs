//! Optional journal for trusted, already verified checkout refund instructions.
//! Lock the same USD balance row as credit and inference before reading totals.
use super::{PostgresWallet, Tx};
use kernel::model::{AccountId, CreditId, Currency, Money, SignedMoney, UnixMillis};
use kernel::ports::Clock;

#[cfg(test)]
mod tests;

/// Immutable refund instruction. Replays must match every field.
#[derive(Clone)]
pub struct RefundOrder {
    /// Global internal order ID.
    pub id: String,
    /// Original wallet owner.
    pub account: AccountId,
    /// Original wallet credit ID.
    pub credit: CreditId,
    /// Original Console payment ID.
    pub payment: String,
    /// Positive whole cents expressed in USD nanos.
    pub amount: Money,
    /// Operator responsible for resolving this order.
    pub owner: String,
    /// Review deadline. Expiry never releases a reservation.
    pub due_at: UnixMillis,
}

/// Only final authenticated provider decisions may close an order.
pub struct RefundNotice {
    /// Unique provider event.
    pub event_id: String,
    /// Unique provider refund reference.
    pub provider_ref: String,
    /// Confirmed success or definitive failure.
    pub status: RefundStatus,
}

/// Recorded state, including the result of an exact replay.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum RefundStatus {
    /// Funds remain frozen until final evidence arrives.
    Pending,
    /// Money returned through the original payment channel.
    Succeeded,
    /// Provider confirmed no refund. The reservation was released.
    Failed,
}

/// A storage failure can mean an unknown commit outcome. Retry only the same instruction.
#[derive(Debug, thiserror::Error)]
pub enum RefundError {
    /// Invalid terms, amount or clock.
    #[error("invalid refund")]
    Invalid,
    /// A different instruction or decision already owns this identifier.
    #[error("refund conflict")]
    Conflict,
    /// No matching eligible original payment, reservation or accounting evidence.
    #[error("unverified refund")]
    Unverified,
    /// Insufficient uncommitted original value or available balance.
    #[error("refund limit exceeded")]
    Limit,
    /// The database could not confirm this operation.
    #[error("refund storage failure")]
    Storage(#[from] sqlx::Error),
}

type Result<T> = std::result::Result<T, RefundError>;
const CENT: u64 = 10_000_000;

fn signed(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| RefundError::Invalid)
}
fn usd(n: i64) -> Result<Money> {
    Ok(Money::new(
        Currency::Usd,
        u64::try_from(n).map_err(|_| RefundError::Unverified)?,
    ))
}

async fn limit(
    tx: &mut Tx<'_>,
    a: &AccountId,
    c: &CreditId,
    p: &str,
    clock: &(impl Clock + Sync),
) -> Result<(Money, i64)> {
    let free: i64 = sqlx::query_scalar(
        "SELECT available FROM balances WHERE account=$1 AND currency='usd' FOR UPDATE",
    )
    .bind(&a.0)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(RefundError::Unverified)?;
    let now = signed(clock.now().0)?;
    let (original, completed, pending): (i64,i64,i64) = sqlx::query_as(
        "SELECT c.amount,
           coalesce(sum(s.amount) FILTER(WHERE s.status='succeeded'),0)::bigint,
           coalesce(sum(s.amount) FILTER(WHERE s.status='pending'),0)::bigint
         FROM billing_refundable_credits c LEFT JOIN billing_refund_status s USING(account,credit_id)
         WHERE c.account=$1 AND c.credit_id=$2 AND c.payment_id=$3 AND c.at<=$4
           AND (SELECT version FROM billing_refund_schema)=1
           AND (SELECT held FROM balances WHERE account=c.account AND currency=c.currency)
               = coalesce((SELECT sum(amount) FROM holds WHERE account=c.account
                     AND currency=c.currency AND state='open'),0)
               + coalesce((SELECT sum(amount) FROM billing_refund_status WHERE account=c.account
                     AND currency=c.currency AND status='pending'),0)
           AND NOT EXISTS(SELECT FROM billing_refund_issues i JOIN billing_refund_orders o USING(refund_id)
             WHERE o.account=c.account AND i.reason<>'overdue')
         GROUP BY c.amount"
    )
    .bind(&a.0)
    .bind(&c.0)
    .bind(p)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(RefundError::Unverified)?;
    let max = billing_domain::refundable(
        usd(original)?,
        usd(completed)?,
        usd(pending)?,
        SignedMoney::new(Currency::Usd, free),
    )
    .ok_or(RefundError::Unverified)?;
    Ok((
        Money::new(Currency::Usd, max.minor_units / CENT * CENT),
        now,
    ))
}

impl<C> PostgresWallet<C> {
    /// Explicitly provision the isolated refund journal after migration 0012 and Console checkout.
    /// Requires all wallet readers to support the combined journal. Never called at startup.
    ///
    /// # Errors
    /// Refuses a missing checkout source, schema collision or incompatible version.
    pub async fn install_refunds(pool: &sqlx::PgPool) -> Result<()> {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT set_config('search_path',quote_ident(current_schema()),true)")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('billing.refund.'||current_schema(),1))",
        )
        .execute(&mut *tx)
        .await?;
        let present: bool =
            sqlx::query_scalar("SELECT to_regclass('billing_refund_schema') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?;
        if !present {
            sqlx::raw_sql(include_str!("refund/migrations/v1.sql"))
                .execute(&mut *tx)
                .await?;
        }
        let version: i32 = sqlx::query_scalar("SELECT version FROM billing_refund_schema")
            .fetch_one(&mut *tx)
            .await?;
        if version != 1 {
            return Err(RefundError::Unverified);
        }
        tx.commit().await?;
        Ok(())
    }
}

impl<C: Clock + Sync> PostgresWallet<C> {
    /// Read the current whole-cent ceiling. This quote does not reserve funds.
    ///
    /// # Errors
    /// Unknown payment, inconsistent evidence or unavailable storage.
    pub async fn refund_limit(
        &self,
        account: &AccountId,
        credit: &CreditId,
        payment: &str,
    ) -> Result<Money> {
        let mut tx = self.pool.begin().await?;
        let (value, _) = limit(&mut tx, account, credit, payment, &self.clock).await?;
        tx.commit().await?;
        Ok(value)
    }

    /// Reserve funds once. A replay returns the recorded state without moving money.
    ///
    /// # Errors
    /// Rejects invalid, conflicting, unverified or over-limit orders and storage errors.
    pub async fn reserve_refund(&self, order: &RefundOrder) -> Result<RefundStatus> {
        self.refund(order, None).await
    }

    /// Record an authenticated terminal decision against exactly the original terms.
    /// This method does not authenticate webhooks or contact any payment provider.
    ///
    /// # Errors
    /// Rejects unknown reservations, conflicting evidence or unconfirmed commits.
    pub async fn finish_refund(
        &self,
        order: &RefundOrder,
        notice: &RefundNotice,
    ) -> Result<RefundStatus> {
        self.refund(order, Some(notice)).await
    }

    async fn refund(&self, o: &RefundOrder, n: Option<&RefundNotice>) -> Result<RefundStatus> {
        if o.amount.currency != Currency::Usd
            || o.amount.minor_units == 0
            || !o.amount.minor_units.is_multiple_of(CENT)
        {
            return Err(RefundError::Invalid);
        }
        let mut tx = self.pool.begin().await?;
        let (max, now) = limit(&mut tx, &o.account, &o.credit, &o.payment, &self.clock).await?;
        let existing: Option<(bool, String, Option<String>)> = sqlx::query_as(
            "SELECT account=$2 AND credit_id=$3 AND payment_id=$4 AND amount=$5 AND owner=$6
                AND due_at=$7 AND opened_at<=$8,status,provider_ref
             FROM billing_refund_status WHERE refund_id=$1",
        )
        .bind(&o.id)
        .bind(&o.account.0)
        .bind(&o.credit.0)
        .bind(&o.payment)
        .bind(signed(o.amount.minor_units)?)
        .bind(&o.owner)
        .bind(signed(o.due_at.0)?)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let status = match (existing, n) {
            (Some((false, _, _)), _) => return Err(RefundError::Conflict),
            (None, Some(_)) => return Err(RefundError::Unverified),
            (None, None) => {
                if o.amount.minor_units > max.minor_units {
                    return Err(RefundError::Limit);
                }
                if signed(o.due_at.0)? <= now {
                    return Err(RefundError::Invalid);
                }
                sqlx::query(
                    "INSERT INTO billing_refund_orders
                    (refund_id,account,credit_id,payment_id,currency,amount,owner,due_at,opened_at)
                    VALUES($1,$2,$3,$4,'usd',$5,$6,$7,$8)",
                )
                .bind(&o.id)
                .bind(&o.account.0)
                .bind(&o.credit.0)
                .bind(&o.payment)
                .bind(signed(o.amount.minor_units)?)
                .bind(&o.owner)
                .bind(signed(o.due_at.0)?)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                post(&mut tx, o, RefundStatus::Pending).await?;
                RefundStatus::Pending
            }
            (Some((_, state, reference)), notice) => {
                let prior = match state.as_str() {
                    "pending" => RefundStatus::Pending,
                    "succeeded" => RefundStatus::Succeeded,
                    "failed" => RefundStatus::Failed,
                    _ => return Err(RefundError::Unverified),
                };
                if let Some(msg) = notice {
                    confirm(&mut tx, o, msg, prior, reference.as_deref(), now).await?;
                    msg.status
                } else {
                    prior
                }
            }
        };
        tx.commit().await?;
        Ok(status)
    }
}

async fn confirm(
    tx: &mut Tx<'_>,
    o: &RefundOrder,
    n: &RefundNotice,
    prior: RefundStatus,
    reference: Option<&str>,
    now: i64,
) -> Result<()> {
    let state = match n.status {
        RefundStatus::Pending => return Err(RefundError::Invalid),
        RefundStatus::Succeeded => "succeeded",
        RefundStatus::Failed => "failed",
    };
    if prior == RefundStatus::Pending {
        let result = sqlx::query(
            "INSERT INTO billing_refund_results VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        )
        .bind(&o.id)
        .bind(&n.provider_ref)
        .bind(state)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(RefundError::Conflict);
        }
        post(tx, o, n.status).await?;
    } else if prior != n.status || reference != Some(&n.provider_ref) {
        return Err(RefundError::Conflict);
    }
    sqlx::query("INSERT INTO billing_refund_events VALUES($1,$2) ON CONFLICT DO NOTHING")
        .bind(&n.event_id)
        .bind(&o.id)
        .execute(&mut **tx)
        .await?;
    let same: bool =
        sqlx::query_scalar("SELECT refund_id=$2 FROM billing_refund_events WHERE event_id=$1")
            .bind(&n.event_id)
            .bind(&o.id)
            .fetch_one(&mut **tx)
            .await?;
    if !same {
        return Err(RefundError::Conflict);
    }
    Ok(())
}

async fn post(tx: &mut Tx<'_>, o: &RefundOrder, status: RefundStatus) -> Result<()> {
    let amount = signed(o.amount.minor_units)?;
    let (available, held) = match status {
        RefundStatus::Pending => (-amount, amount),
        RefundStatus::Succeeded => (0, -amount),
        RefundStatus::Failed => (amount, -amount),
    };
    let changed = sqlx::query(
        "UPDATE balances SET available=available+$2,held=held+$3
        WHERE account=$1 AND currency='usd' AND held+$3>=0 AND ($2>=0 OR available>=-$2)",
    )
    .bind(&o.account.0)
    .bind(available)
    .bind(held)
    .execute(&mut **tx)
    .await?;
    let pair = sqlx::query(
        "INSERT INTO billing_refund_entries
        SELECT * FROM billing_refund_expected WHERE refund_id=$1 AND terminal=$2",
    )
    .bind(&o.id)
    .bind(status != RefundStatus::Pending)
    .execute(&mut **tx)
    .await?;
    if changed.rows_affected() != 1 || pair.rows_affected() != 2 {
        return Err(RefundError::Unverified);
    }
    Ok(())
}
