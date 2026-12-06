# billing

BurnCloud 计费实现仓库。契约在 [burncloud/next](https://github.com/burncloud/next)，rev 钉在 `crates/billing-domain/Cargo.toml`。

`crates/billing-domain` 是纯逻辑：冻结、结算、释放、账本不变式、按模型单价计价（`ModelPrice`），以及按模型名精确查价的价格表快照（`PriceBook`，实现 `Pricing<Usage = ModelUsage>`）。它不访问数据库。余额行不存在时返回 `WalletError::Storage`。`Revenue` 按币种分开记。next 钉 rev `1ade95505162592830fd274d185e11c4ef7f8bd1`：`billing` `=0.6.0`，`kernel` `=0.5.0`。IO 依赖由 `crates/billing-domain/bans.toml` 禁止，`cargo test` 会核对清单。`crates/billing-memory` 只用于测试，不作生产实现。`crates/billing-postgres` 是 Postgres 钱包，并用 `PostgresPrices::load` 从 `model_prices` 表读出 `PriceBook`。它的测试需要 `DATABASE_URL`，没有就失败。

`PostgresWallet` 和测试用的内存钱包实现 next 的 `Funding`（`open_account` / `credit`）以及 `Wallet::open_holds_created_before`。首期只收 USD：`open_account` 和 `credit` 遇到其他币种返回 `FundingRejection::UnsupportedCurrency`，`credits` 表也只收 `usd`。`open_account` 为 `(账户, USD)` 建一行余额为 0 的记录，已存在就返回 `Opened::AlreadyOpen`。`credit` 按 `(账户, 入账单号)` 去重：同单号同金额返回 `Credited::AlreadyApplied`，金额不同返回 `FundingRejection::ConflictingCredit`。入账在一个事务里把 `available` 和 `deposited` 加同一个数，在 `credits` 表记一行，并在 `entries` 写两条分录：借 `Funding`、贷 `Available(账户)`，`reference` 是 `EntryRef::Credit(入账单号)`；重复入账不记分录。`check_ledger` 从 `Funding` 借方推导充值总额，守恒式为 `available + held == Funding 借方合计 - revenue`，并逐账户核对 `Available`、`Held` 分录净额和钱包表里的 `available`、`held`。钱包时钟超过 `i64::MAX` 时，入账、冻结、结算、释放返回 `PostgresError::ClockOutOfRange`。`hold` 成功时返回 `HoldId`，并和这笔冻结一起保存。Postgres 在插入时写入 `gen_random_uuid()`，列是 `holds.hold_token`；迁移 `0006` 先给已有行回填随机值，再把列设成 `NOT NULL`，空字符串会被拒绝。内存钱包只用于测试，令牌是该钱包里从 1 起的十进制数。`settle` 和 `release` 只在冻结仍是 `open` 时比较令牌：没有记录、已经结算、已经释放保持原来的拒绝，不比较令牌；令牌对不上返回 `HoldMismatch`，冻结和余额不动。`hold` 失败不返回令牌，也不留下冻结。没开户的账户冻结时仍返回 `WalletError::Storage(PostgresError::MissingBalance)`，不当作余额不足。`holds.created_at` 由钱包时钟写入，`open_holds_created_before` 按它列出未完成的冻结，每条 `PendingHold.hold` 是冻结时保存的 `HoldId`；迁移 `0003` 用每笔冻结最早一条 `held` 分录的时间回填旧行，金额为 0 的冻结没有分录，回填 0；金额大于 0 却没有 `held` 分录的冻结会让迁移失败。

迁移 `0006_hold_token` 把已有行的 `holds.hold_token` 回填成随机值。迁移前创建、当时仍未结束的冻结从未把 `HoldId` 交给调用方，所以从 API 做 `settle` 或 `release` 会返回 `HoldMismatch`。要关掉这样一笔冻结，从该 `holds` 行读出 `hold_token`，把它当作 `HoldId` 传给 `settle` 或 `release`。

`settle` 收下调用方给的 `PricingBasis`（渠道、官网模型名、售价版本、进价、售价、客户类型、请求到达时刻），这一次结算写出的每条分录都带上它；冻结、释放和入账的分录不带。Postgres 把它存进迁移 `0008_settlement_basis` 新建的 `settlement_bases` 表，一次结算一行，分录用 `entries.basis_id` 指向这一行；迁移前的分录 `basis_id` 为空。

根清单是 virtual workspace，`[workspace.lints.rust] unsafe_code = "forbid"` 与原来的 `[lints.rust]` 是同一条规则。成员只写 `[lints] workspace = true`。新建 crate 的这张 lints 表相对空基线有变化，`protected-paths` 会失败，要由 Code Owner 人工审。

`.github/workflows/ci.yml` 调用 [burncloud/ci](https://github.com/burncloud/ci) 的共享工作流，`uses` 钉 `@latest`，并打开 `postgres: true`。

## 本地复现

需要 `rust-toolchain.toml` 里的 `1.100.0`（含 `clippy` 和 `rustfmt`）。

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings -W clippy::pedantic -D clippy::allow_attributes_without_reason
cargo test --locked --workspace --all-targets --all-features
```

## 迁移 0009（`statement_indexes`）在线建索引评估、停机窗口与回滚

迁移 `crates/billing-postgres/migrations/0009_statement_indexes.sql` 在 `entries` 表上以普通 `CREATE INDEX` 创建了三个部分索引：`entries_held_debit_by_account`、`entries_request_by_account` 与 `entries_credit_by_account`。PostgreSQL 执行普通 `CREATE INDEX` 时会对 `entries` 持 `SHARE` 锁：期间允许只读查询（`SELECT`），但会阻塞并发写入（`INSERT`、`UPDATE`、`DELETE`，即 `hold`、`settle`、`release`、`credit`）。

### 结论：继续保留迁移 0009 的普通 `CREATE INDEX`，不新增在线建索引迁移

当前不另做新迁移（不新增 `0010`），也不改动已合并的 `0001`–`0009`，理由如下：

1. **当前未开卖、表规模极小**：现阶段新部署为空表、现有开发/测试库 `entries` 行数极小，三个部分索引的建索引与写锁耗时仅为毫秒级，不需要为在线建索引引入额外复杂度。
2. **对已执行 `0009` 的库没有收益**：普通 `CREATE INDEX` 与 `CREATE INDEX CONCURRENTLY` 产出的 B-tree 索引结构及运行时查询性能一致；已执行过 `0009` 的库三个索引已经存在，新增 `0010` 重建没有必要。
3. **对尚未执行 `0009` 的库，新增 `0010` 仍绕不开 `0009`**：已合并的 `0001`–`0009` 不可回溯修改，`PostgresWallet::migrate()` 按版本号顺序执行（`0008 -> 0009 -> 0010`），因此新增 `0010` 无法避免 `0009` 本身的普通 `CREATE INDEX` 写锁。

### `CONCURRENTLY` 与 `sqlx` 默认迁移事务的冲突及处理方案

- **冲突根因**：
  1. PostgreSQL 禁止在事务块内执行 `CREATE INDEX CONCURRENTLY` 或 `DROP INDEX CONCURRENTLY`（报错 SQLSTATE `25001`：`cannot run inside a transaction block`）。
  2. `billing-postgres`（`sqlx = "=0.9.1"`）在 `crates/billing-postgres/src/wallet.rs` 的 `migrations()` 中为 `0001`–`0009` 全部传入 `Migration::new(..., false)`（`no_tx = false`），`Migrator::with_migrations(migrations).run(pool)` 默认把每条迁移包在 `BEGIN ... COMMIT` 事务中执行；直接把 `CONCURRENTLY` 写进默认迁移必然失败。
  3. 即使在未来新编号迁移中将 `no_tx` 设为 `true`，`sqlx-postgres 0.9.1` 仍通过单次 `conn.execute(migration.sql)` 把整份 SQL 发往服务端；PostgreSQL 简单查询协议对**多条语句拼成的同一查询串**仍会启用隐式事务块，因此单份迁移里写多条 `CREATE INDEX CONCURRENTLY` 依然会触发 `25001`。此外，`no_tx = true` 时建索引与写 `_sqlx_migrations` 不在同一事务内：若建索引中途失败留下 `INVALID` 索引（`pg_index.indisvalid = false`），不能靠 `IF NOT EXISTS` 自动重试——`IF NOT EXISTS` 会跳过已存在的坏索引并把迁移标为成功，导致静默缺失有效索引。同时 `Migrator` 在整个 `migrate()` 期间持库级会话咨询锁（`pg_advisory_lock`），在应用启动路径里对大表跑在线建索引会阻塞其他副本启动并可能触发探针超时。
- **未来需要在线建索引时的处理方案（针对 `>= 0010` 的新索引或大表维护）**：
  1. **首选拆出独立迁移任务或运维带外执行**：将大表在线建索引从应用启动热路径拆离，或在目标 schema 的非事务 `psql` 会话中逐条执行 `CREATE INDEX CONCURRENTLY`；每条执行后查询 `pg_index` 核验 `indisvalid = true AND indisready = true`；若失败留下 `INVALID` 索引，先在非事务会话执行 `DROP INDEX CONCURRENTLY IF EXISTS <index_name>` 清理后再重试。
  2. **若必须纳入 `sqlx` 迁移（仅限全新编号 `>= 0010`）**：在 `Migration::new(..., true)` 显式启用 `no_tx = true`，**每份迁移文件严格只放一条 SQL 语句**（不把多条 `CONCURRENTLY` 或其他 DDL 混在同文件），并在独立的一次性迁移作业中执行、配合部署前后的 `pg_index.indisvalid` 巡检；不要把 `IF NOT EXISTS` 当作 `INVALID` 索引的自动自愈手段。
  3. **注意与 `0009` 的交互**：`0009_statement_indexes.sql` 中的 `CREATE INDEX` 不带 `IF NOT EXISTS`。对尚未跑过 `0009` 的库，**不得**先在带外手工创建这三条同名索引再跑 `PostgresWallet::migrate()`，否则 `0009` 会因 `42P07`（索引已存在）失败。

### 何时需要重新评估

出现以下任一情况时，必须重新评估并在合入或升级前制定在线方案或维护窗口：

1. **存在停留在 `<= 0008` 的存量大库待升级到 `0009`**：上线或开卖前，若任意未执行 `0009` 的目标库 `entries` 行数达到 `>= 100,000` 行（或表体积 `>= 100 MB`，或预演环境实测执行 `0009` 写锁耗时 `> 1 秒`），不得在业务高峰期直接启动调用 `migrate()`，须按下方停机窗口执行。
2. **开卖后在热表新增索引（`>= 0010`）**：当 `entries`、`holds`、`balances`、`settlement_bases` 任一表达到 `>= 100,000` 行或实测普通 `CREATE INDEX` 写锁超过 `1 秒` 时，后续新增索引迁移不得再默认走事务内普通 `CREATE INDEX`，须改走上述在线建索引处理方案。
3. **上线后 `0009` 索引膨胀需重建**：由运维直接在目标 schema 的非事务会话执行 `REINDEX INDEX CONCURRENTLY` 维护，不改 `0009` 也不新增应用迁移。

### 停机窗口与回滚

- **停机窗口（针对尚未执行 `0009` 的库升级）**：
  - 当前未开卖的空表或小表：无需停机窗口，直接执行 `PostgresWallet::migrate()` 即可（毫秒级写锁）。
  - 若触发上述大表再评估阈值：先在同规模克隆库实测 `0009` 耗时以确定窗口长度，再在低峰期安排短维护窗口——摘流或暂停写入 `entries` 的网关实例，运行独立迁移任务执行 `0009` 后恢复流量。由于 `0009` 在 `sqlx` 事务内执行，若中途失败会自动回滚，不会留下 `INVALID` 或半成品索引。
- **回滚策略（兼顾 `VersionMissing(9)` 与零数据丢失）**：
  - `0009` 只建索引、不改表结构与数据，但执行后会在 `_sqlx_migrations` 记录版本 `9`。`PostgresWallet::migrate()` 使用 `Migrator::with_migrations(migrations)` 且默认开启缺失版本校验（`ignore_missing = false`），因此库已执行 `0009` 后，只注册了 `0001`–`0008` 的旧二进制在启动时调用 `PostgresWallet::migrate()` 会返回 `PostgresError::Migrate`（内层 `sqlx::migrate::MigrateError::VersionMissing(9)`）；已启动未重启的旧实例读写表不受影响。
  - **推荐前滚（roll-forward）**：保持数据库、三个索引与 `_sqlx_migrations` 不变，用包含 `0009` 的版本前滚修复上层代码，数据零丢失且无滚动发布竞态。
  - **若必须回退旧二进制**：
    - 若部署已将迁移拆为独立任务、旧二进制启动不调用 `PostgresWallet::migrate()`：直接回退旧二进制即可，保留三个部分索引对旧查询完全无害，零数据丢失。
    - 若旧二进制启动必须调用 `PostgresWallet::migrate()`：仅可在停机维护窗口执行——先停掉全部含 `0009` 的新版本实例（防止新旧并存竞态）；再在目标 schema 的非事务会话依次执行 `DROP INDEX CONCURRENTLY IF EXISTS entries_held_debit_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS entries_request_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS entries_credit_by_account;` 并核验当前 schema 的 `pg_indexes` 中三个索引均已删除；最后才删除 `_sqlx_migrations` 中 `version = 9` 的记录并启动旧二进制。**禁止**在未删齐三个索引时只删 `_sqlx_migrations` 的版本 `9` 记录（会导致下次升级重跑不带 `IF NOT EXISTS` 的 `0009` 时因 `42P07` 持续失败）；**禁止**用升级前整库备份回档（会丢失升级后的充值、冻结与结算分录）。
