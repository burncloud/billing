use billing::errors::{BillingRejection, WalletError};
use billing::model::PricingBasis;
use billing_domain::validate_pricing_basis;
use kernel::model::{CustomerType, Money};

use super::{currency_code, database, Tx};
use crate::PostgresError;

const COLUMNS: [&str; 6] = [
    "cost_input",
    "cost_cached_input",
    "cost_output",
    "selling_input",
    "selling_cached_input",
    "selling_output",
];

#[cfg(test)]
thread_local! {
    static VALIDATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
pub(super) fn take_validation_count() -> usize {
    VALIDATIONS.with(|count| count.replace(0))
}
#[derive(Clone, Copy)]
pub(super) struct ValidatedBasis<'a> {
    basis: &'a PricingBasis,
    customer: &'static str,
}
impl<'a> ValidatedBasis<'a> {
    pub(super) fn validate(basis: &'a PricingBasis) -> Result<Self, WalletError<PostgresError>> {
        #[cfg(test)]
        VALIDATIONS.with(|count| count.set(count.get() + 1));
        validate_pricing_basis(basis).map_err(WalletError::Rejected)?;
        let customer = customer_code(basis.customer).map_err(WalletError::Storage)?;
        Ok(Self { basis, customer })
    }
    pub(super) const fn as_basis(self) -> &'a PricingBasis {
        self.basis
    }
}

pub(super) async fn insert_basis(
    tx: &mut Tx<'_>,
    validated: ValidatedBasis<'_>,
) -> Result<i64, WalletError<PostgresError>> {
    let basis = validated.basis;
    let at =
        i64::try_from(basis.at.0).map_err(|_| WalletError::Rejected(BillingRejection::Overflow))?;
    let mut query = sqlx::query_scalar::<_, i64>(
        "INSERT INTO settlement_bases (channel, model, price_version, customer, at, cost_input_currency, cost_input, cost_cached_input_currency, cost_cached_input, cost_output_currency, cost_output, selling_input_currency, selling_input, selling_cached_input_currency, selling_cached_input, selling_output_currency, selling_output) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17) RETURNING id",
    )
    .bind(basis.channel.0.as_str())
    .bind(basis.model.0.as_str())
    .bind(basis.price.0.as_str())
    .bind(validated.customer)
    .bind(at);
    for price in prices(basis) {
        let minor = i64::try_from(price.minor_units)
            .map_err(|_| WalletError::Rejected(BillingRejection::Overflow))?;
        query = query
            .bind(currency_code(price.currency).map_err(WalletError::Storage)?)
            .bind(minor);
    }
    query
        .fetch_one(&mut **tx)
        .await
        .map_err(|error| WalletError::Storage(database(error)))
}

const fn prices(basis: &PricingBasis) -> [Money; 6] {
    [
        basis.cost.input,
        basis.cost.cached_input,
        basis.cost.output,
        basis.selling.input,
        basis.selling.cached_input,
        basis.selling.output,
    ]
}

fn customer_code(customer: CustomerType) -> Result<&'static str, PostgresError> {
    match customer {
        CustomerType::Cheapest => Ok("cheapest"),
        CustomerType::Stable => Ok("stable"),
        CustomerType::Quality => Ok("quality"),
        _ => Err(PostgresError::UnsupportedCustomer(customer)),
    }
}

#[cfg(test)]
pub(super) const SELECT_COLUMNS: &str = "b.channel AS basis_channel, b.model AS basis_model, b.price_version AS basis_price_version, b.customer AS basis_customer, b.at AS basis_at, b.cost_input_currency, b.cost_input, b.cost_cached_input_currency, b.cost_cached_input, b.cost_output_currency, b.cost_output, b.selling_input_currency, b.selling_input, b.selling_cached_input_currency, b.selling_cached_input, b.selling_output_currency, b.selling_output";

pub(super) fn basis_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<Option<PricingBasis>, PostgresError> {
    use billing::model::{SellingPriceVersionId, TokenPrices};
    use kernel::model::{ChannelId, ModelId, UnixMillis};
    use sqlx::Row;

    let id: Option<i64> = row.try_get("basis_id").map_err(database)?;
    if id.is_none() {
        return Ok(None);
    }
    let text = |name: &str| row.try_get::<String, _>(name).map_err(database);
    let mut read = COLUMNS.iter().map(|name| {
        let currency = super::parse_currency(&text(&format!("{name}_currency"))?)?;
        let minor_units: i64 = row.try_get(*name).map_err(database)?;
        let minor_units =
            u64::try_from(minor_units).map_err(|_| PostgresError::AmountOutOfRange)?;
        Ok::<_, PostgresError>(Money::new(currency, minor_units))
    });
    let mut next = || read.next().unwrap_or(Err(PostgresError::UnknownEntry));
    let cost = TokenPrices::new(next()?, next()?, next()?);
    let selling = TokenPrices::new(next()?, next()?, next()?);
    let customer = match text("basis_customer")?.as_str() {
        "cheapest" => CustomerType::Cheapest,
        "stable" => CustomerType::Stable,
        "quality" => CustomerType::Quality,
        _ => return Err(PostgresError::UnknownEntry),
    };
    let at: i64 = row.try_get("basis_at").map_err(database)?;
    Ok(Some(PricingBasis::new(
        ChannelId::new(text("basis_channel")?),
        ModelId::new(text("basis_model")?),
        SellingPriceVersionId::new(text("basis_price_version")?),
        cost,
        selling,
        customer,
        UnixMillis::new(u64::try_from(at).map_err(|_| PostgresError::ClockOutOfRange)?),
    )))
}
