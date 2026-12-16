use kernel::model::{
    AccountId, CreditId, Currency, KeyId, Money, RequestId, SignedMoney, UnixMillis,
};

/// 用原始测试名称构造账户标识。
#[must_use]
pub fn account_id(name: &str) -> AccountId {
    AccountId(name.to_owned())
}

/// 用原始测试名称构造请求标识。
#[must_use]
pub fn request_id(name: &str) -> RequestId {
    RequestId(name.to_owned())
}

/// 用原始测试名称构造密钥标识。
#[must_use]
pub fn key_id(name: &str) -> KeyId {
    KeyId(name.to_owned())
}

/// 保留空字符串，供入账拒绝用例使用。
#[must_use]
pub fn credit_id(name: &str) -> CreditId {
    CreditId(name.to_owned())
}

/// 构造测试时刻，单位为毫秒。
#[must_use]
pub const fn millis(value: u64) -> UnixMillis {
    UnixMillis(value)
}

/// 用最小单位构造非负美元金额。
#[must_use]
pub const fn usd(minor_units: u64) -> Money {
    Money {
        currency: Currency::Usd,
        minor_units,
    }
}

/// 用最小单位构造有符号美元余额，保留负值。
#[must_use]
pub const fn signed_usd(minor_units: i64) -> SignedMoney {
    SignedMoney {
        currency: Currency::Usd,
        minor_units,
    }
}
