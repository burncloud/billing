/// `Wallet::Error`，也是 `PostgresPrices::load` 的错误。包住数据库失败、迁移失败，以及读到的坏数据。
#[derive(Debug, thiserror::Error)]
pub enum PostgresError {
    /// 目标账户在对应币种下缺少余额行。
    #[error("没有余额行")]
    MissingBalance,
    /// 余额行上的冻结额小于当前未结束冻结总额。
    #[error("余额行上的冻结额小于未完成冻结")]
    HeldBelowOpen,
    /// 底层数据库执行或连接错误。
    #[error("数据库错误")]
    Database(#[source] Box<sqlx::Error>),
    /// 数据库迁移执行失败。
    #[error("迁移失败")]
    Migrate(#[source] Box<sqlx::migrate::MigrateError>),
    /// 时间戳超出数据库 `BIGINT` 可存范围。
    #[error("时钟超出数据库能存的范围")]
    ClockOutOfRange,
    /// 金额超出数据库或已校验整数范围。
    #[error("金额超出已校验范围")]
    AmountOutOfRange,
    /// 表中读出的币种无法识别。
    #[error("币种无法识别")]
    UnknownCurrency,
    /// 表中读出的冻结状态无法识别。
    #[error("冻结状态无法识别")]
    UnknownHold,
    /// 表中读出的分录类型或方向无法识别。
    #[error("分录无法识别")]
    UnknownEntry,
    /// 价格表中的某一行未能通过单价校验。
    #[error("价格行不合法：{model}")]
    InvalidPrice {
        /// 校验失败的模型标识原文。
        model: String,
        /// 具体的单价拒绝原因。
        reason: billing_domain::PriceRejection,
    },
    /// 价格表中存在重复的模型记录。
    #[error("价格表里有重复模型")]
    DuplicateModel,
}
