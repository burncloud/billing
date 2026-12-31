#![forbid(unsafe_code)]
//! 计费领域纯逻辑：计价、开户与入账、冻结/结算/释放记账，以及账本不变量校验。

mod funding;
mod invariant;
mod posting;
mod price_book;
mod pricing;
mod refund;
pub use refund::refundable;

pub use billing::errors::{FundingError, FundingRejection};
pub use billing::model::{Credited, Opened, PendingHold};
pub use funding::{
    check_credit_input, check_funding_currency, credit_entries, post_credit, CreditApplied,
    CreditPosting, CreditRequest, FundingRow,
};
pub use invariant::{
    check_ledger, deposits_in, request_held_flat, AccountFunds, CurrencyFunds, InvariantViolation,
};
pub use kernel::model::CreditId;
pub use posting::{
    post_hold, post_release, post_settle, post_settle_priced, validate_pricing_basis, ExistingHold,
    HoldRequest, OpenHold, Posted, ReleaseRequest, SettleRequest, SpendSoFar, StorageFault,
    WalletSnapshot,
};
pub use price_book::{DuplicateModel, PriceBook, PriceLookupError};
pub use pricing::{
    ModelPrice, NanosPerMillionTokens, PriceRejection, PricingError, TOKENS_PER_PRICE_UNIT,
};

#[cfg(test)]
mod manifest {
    #[test]
    fn dependencies_stay_on_the_next_contracts() {
        let manifest = include_str!("../Cargo.toml");
        let bans = include_str!("../bans.toml");
        let mut names = Vec::new();
        let mut in_dependencies = false;
        for line in manifest.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_dependencies = trimmed == "[dependencies]";
                continue;
            }
            if !in_dependencies || trimmed.is_empty() {
                continue;
            }
            let Some((name, _)) = trimmed.split_once('=') else {
                continue;
            };
            names.push(name.trim());
        }
        assert_eq!(names, ["billing", "kernel"]);
        for name in ["sqlx", "tokio", "reqwest", "postgres", "hyper"] {
            assert!(!names.contains(&name), "{name}");
            let needle = format!("name = \"{name}\"");
            assert!(bans.contains(&needle), "{name}");
        }
    }
}
