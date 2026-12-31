# billing

Billing 0.7.0 改用 Next 0.11.0 的公开构造器。下游需同步更新类型，并在匹配 `StorageFault`、`PostgresError` 和 `InvariantViolation` 时处理新增错误。遇到无法识别的币种、客户类型或分录时停止操作，保留输入供核查。原有账表和迁移不变。

BurnCloud 计费实现仓库。契约在 [burncloud/next](https://github.com/burncloud/next)，rev 钉在 `crates/billing-domain/Cargo.toml`。

`crates/billing-domain` 是纯逻辑：冻结、结算、释放、账本不变式、按模型单价计价（`ModelPrice`），以及按模型名精确查价的价格表快照（`PriceBook`，实现 `Pricing<Usage = ModelUsage>`）。它不访问数据库。余额行不存在时返回 `WalletError::Storage`。`Revenue` 按币种分开记。next 钉 rev `c116e4136118963ee5096bfbc686dc7a9fdd500d`：`billing` `=0.11.0`，`kernel` `=0.11.0`。IO 依赖由 `crates/billing-domain/bans.toml` 禁止，`cargo test` 会核对清单。`crates/billing-memory` 只用于测试，不作生产实现。`crates/billing-postgres` 是 Postgres 钱包，并用 `PostgresPrices::load` 从 `model_prices` 表读出 `PriceBook`。它的测试需要 `DATABASE_URL`，没有就失败。

`PostgresWallet` 和测试用的内存钱包实现 next 的 `Funding`（`open_account` / `credit`）以及 `Wallet::open_holds_created_before`。首期只收 USD：`open_account` 和 `credit` 遇到其他币种返回 `FundingRejection::UnsupportedCurrency`，`credits` 表也只收 `usd`。`open_account` 为 `(账户, USD)` 建一行余额为 0 的记录，已存在就返回 `Opened::AlreadyOpen`。`credit` 按 `(账户, 入账单号)` 去重：同单号同金额返回 `Credited::AlreadyApplied`，金额不同返回 `FundingRejection::ConflictingCredit`。入账在一个事务里把 `available` 和 `deposited` 加同一个数，在 `credits` 表记一行，并在 `entries` 写两条分录：借 `Funding`、贷 `Available(账户)`，`reference` 是 `EntryRef::Credit(入账单号)`；重复入账不记分录。`check_ledger` 从 `Funding` 借方推导充值总额，守恒式为 `available + held == Funding 借方合计 - revenue`，并逐账户核对 `Available`、`Held` 分录净额和钱包表里的 `available`、`held`。钱包时钟超过 `i64::MAX` 时，入账、冻结、结算、释放返回 `PostgresError::ClockOutOfRange`。`hold` 成功时返回 `HoldId`，并和这笔冻结一起保存。Postgres 在插入时写入 `gen_random_uuid()`，列是 `holds.hold_token`；迁移 `0006` 先给已有行回填随机值，再把列设成 `NOT NULL`，空字符串会被拒绝。内存钱包只用于测试，令牌是该钱包里从 1 起的十进制数。`settle` 和 `release` 只在冻结仍是 `open` 时比较令牌：没有记录、已经结算、已经释放保持原来的拒绝，不比较令牌；令牌对不上返回 `HoldMismatch`，冻结和余额不动。`hold` 失败不返回令牌，也不留下冻结。没开户的账户冻结时仍返回 `WalletError::Storage(PostgresError::MissingBalance)`，不当作余额不足。`holds.created_at` 由钱包时钟写入，`open_holds_created_before` 按它列出未完成的冻结，每条 `PendingHold.hold` 是冻结时保存的 `HoldId`；迁移 `0003` 用每笔冻结最早一条 `held` 分录的时间回填旧行，金额为 0 的冻结没有分录，回填 0；金额大于 0 却没有 `held` 分录的冻结会让迁移失败。

迁移 `0006_hold_token` 把已有行的 `holds.hold_token` 回填成随机值。迁移前创建、当时仍未结束的冻结从未把 `HoldId` 交给调用方，所以从 API 做 `settle` 或 `release` 会返回 `HoldMismatch`。要关掉这样一笔冻结，从该 `holds` 行读出 `hold_token`，把它当作 `HoldId` 传给 `settle` 或 `release`。

`settle` 收下调用方给的 `PricingBasis`（渠道、官网模型名、售价版本、进价、售价、客户类型、请求到达时刻），这一次结算写出的每条分录都带上它；冻结、释放和入账的分录不带。`PricingBasis` 中进价与售价的六项单价都必须是 USD，否则返回 `BillingRejection::UnsupportedCurrency`；依据时刻 `at` 或任一单价超过可表示上限（`i64::MAX`）时，内存钱包与 Postgres 都返回 `BillingRejection::Overflow`，且拒绝时不改余额、冻结与分录。Postgres 把它存进迁移 `0008_settlement_basis` 新建的 `settlement_bases` 表，一次结算一行，分录用 `entries.basis_id` 指向这一行；迁移前的分录 `basis_id` 为空。

`settle` 按实际用量结算，不再按冻结额封顶：当实际金额大于冻结额时，从 `available` 补扣差额（复式分录先补冻 `Available -> Held`，再 `Held -> Revenue`），允许 USD 账户进入小额负余额（默认下限 `-$5.00`，即 `-5_000_000_000` 纳单位，见迁移 `0010_allow_negative_available` 去掉 `balances.available >= 0` 约束）。补扣后会低于下限时返回 `BillingRejection::OverdraftLimitExceeded`，冻结保持 `open`、余额与分录不动，待充值后补结；通过限额检查后，可用余额为负时（含 0 额）新 `hold` 返回 `BillingRejection::InsufficientBalance`，充值冲抵负余额并恢复充足后自动恢复。依 `next` `0.11.0` 契约，超额结算不因 `KeyCap` 拒结，完整实际金额计入 `Wallet::spent`，由后续 `hold` 按 `KeyCap` 阻断。`Wallet::balance` 与 `AccountBalances` 返回真实带符号余额（`SignedMoney` / `i64`），不截断为 0；`Funding::credit` 保证单笔 `amount <= i64::MAX` 且 `available + held + amount <= i64::MAX`，避免阻塞既有冻结退回或释放。

迁移 `0011_hold_settlement_contexts` 新增 `hold_settlement_contexts` 表，用于为未结束冻结持久化 `PricingBasis` 与可选的已确认待补结金额（`resolved_amount`）；普通 `Wallet::settle` 在 `PricingBasis` 合法但触达负余额下限返回 `OverdraftLimitExceeded` 时也会在同事务内持久化该上下文，避免后续被误释放。`HoldScanner` 提供单轮扫描 `scan_once` 与默认 10 分钟周期常量 `DEFAULT_SCAN_INTERVAL`（由宿主服务如 `relay-server` 按周期定时驱动并分发返回的 `ScanAlert`）：对创建超过 1 小时的未结束冻结先查持久化上下文与外部用量查询，读得到用量即原子持久化金额并补结（即使超过 24 小时也不自动释放，遇 `OverdraftLimitExceeded` 保持挂起并持续告警待充值补结）；创建超过 1 小时但未满 24 小时且读不到用量时保持挂起不动钱；创建超过 24 小时且仍读不到用量时，通过单事务 `release_if_unreadable` 原子确认无已记录金额后释放并产生 `ScanAlert::ExpiredReleased` 告警。

根清单是 virtual workspace，`[workspace.lints.rust] unsafe_code = "forbid"` 与原来的 `[lints.rust]` 是同一条规则。成员只写 `[lints] workspace = true`。新建 crate 的这张 lints 表相对空基线有变化，`protected-paths` 会失败，要由 Code Owner 人工审。

`.github/workflows/ci.yml` 调用 [burncloud/ci](https://github.com/burncloud/ci) 的共享工作流，`uses` 钉 `@latest`，并打开 `postgres: true`。

## 本地复现

需要 `rust-toolchain.toml` 里的 `1.100.0`（含 `clippy` 和 `rustfmt`）。

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings -W clippy::pedantic -D clippy::allow_attributes_without_reason
cargo test --locked --workspace --all-targets --all-features
```

### T06 微额账本验收

常规测试 `t06_micro_sample` 用现有测试库中的独立 schema 跑 3 笔。完整测试在本机 PostgreSQL 17 临时集群里新建 `burncloud_t06_micro` 库。它会核对监听地址和数据目录，已有同名库时直接失败。下面的命令需要 Bash、PostgreSQL 17 工具和已缓存的 Rust 依赖。退出时停止临时集群，保留数据目录供复核。

```bash
(
  set -eu
  export T06_PG_DIR="$(mktemp -d /tmp/t06-XXXXXXXX)"
  export PGUSER="$(id -un)"
  export PGPASSWORD="$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')"
  echo "$T06_PG_DIR"
  initdb -D "$T06_PG_DIR/db" --no-locale -E UTF8 -A scram-sha-256 --pwfile=<(printf '%s\n' "$PGPASSWORD")
  pg_ctl -D "$T06_PG_DIR/db" -l "$T06_PG_DIR/pg.log" \
    -o "-h 127.0.0.1 -p 56498 -c unix_socket_directories=''" -w start
  trap 'pg_ctl -D "$T06_PG_DIR/db" -m fast -w stop' EXIT
  cargo test --offline --locked -p billing-postgres --lib t06_micro_ten_thousand -- --ignored --nocapture
  DATABASE_URL='postgres://127.0.0.1:56498/burncloud_t06_micro?hostaddr=127.0.0.1' \
    cargo run --offline --locked --bin billing-audit -- 0 11
)
```

每笔给定 1,000 个输入和 500 个输出 Token，无缓存。输入和输出每百万 Token 分别为 0.10 和 0.20 USD。测试用 `ModelPrice` 逐次计价，依次调用 `PostgresWallet` 冻结、读取余额、结算，末笔重试冻结和结算各一次。每笔应为 200,000 纳美元。10,000 笔后，合成余额应从 3.00 降至 1.00 USD，冻结归零，收入 2,000,000,000 纳美元。核对每个请求的借贷方向和计价依据，含期初入账共 40,002 条分录，借贷差额为零。该测试验证计价与结算。服务端分词和用量来源须另行验证。

合成入账和请求时间均为 10 毫秒。最后一条命令在区间 `[0,11)` 上执行独立只读核账。借贷应各计 7,000,000,000 纳美元，分别包含 3.00 USD 入账、2.00 USD 冻结和 2.00 USD 结算。预期 `balanced=true` 且没有待处理请求。

## 迁移 0009（`statement_indexes`）在线建索引评估、停机窗口与回滚

迁移 `crates/billing-postgres/migrations/0009_statement_indexes.sql` 在 `entries` 表上以普通 `CREATE INDEX` 创建了三个部分索引：`entries_held_debit_by_account`、`entries_request_by_account` 与 `entries_credit_by_account`。PostgreSQL 执行普通 `CREATE INDEX` 时会对 `entries` 持 `SHARE` 锁：期间允许只读查询（`SELECT`），但会阻塞并发写入（`INSERT`、`UPDATE`、`DELETE`，即 `hold`、`settle`、`release`、`credit`）。

### 结论：继续保留迁移 0009 的普通 `CREATE INDEX`，不新增在线建索引迁移

当前不另做新迁移（不新增 `0010`），也不改动已合并的 `0001`–`0009`，理由如下：

1. **当前未开卖、表规模极小**：现阶段新部署为空表、现有开发/测试库 `entries` 行数极小，在**无锁竞争**的前提下三个部分索引的建索引与写锁耗时仅为毫秒级，不需要为在线建索引引入额外复杂度（若存在并发长事务或未提交写入，锁等待仍会阻塞建索引及后续写入，见下方「停机窗口与回滚」中的锁等待限制说明）。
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

1. **存在停留在 `<= 0008` 的存量大库待升级到 `0009`**：上线或开卖前，先核查目标库 `_sqlx_migrations` 的当前实际版本；若任意未执行 `0009` 的目标库 `entries`（或待执行迁移涉及的 `holds` 等表）行数达到 `>= 100,000` 行、表体积 `>= 100 MB`，或按目标库实际迁移版本在预演环境实测**完整升级至 `0009`** 的总锁表/写锁耗时 `> 1 秒`，不得在业务高峰期直接启动调用 `migrate()`，须按下方停机窗口执行。
2. **开卖后在热表新增索引（`>= 0010`）**：当 `entries`、`holds`、`balances`、`settlement_bases` 任一表达到 `>= 100,000` 行或实测普通 `CREATE INDEX` 写锁超过 `1 秒` 时，后续新增索引迁移不得再默认走事务内普通 `CREATE INDEX`，须改走上述在线建索引处理方案。
3. **上线后 `0009` 索引膨胀需重建**：由运维直接在目标 schema 的非事务会话执行 `REINDEX INDEX CONCURRENTLY` 维护，不改 `0009` 也不新增应用迁移。

### 停机窗口与回滚

- **停机窗口（针对尚未执行 `0009` 的库升级）**：
  - **空表或小表的无锁竞争前提与锁等待限制**：当前未开卖的空表或小表在**无锁竞争**的前提下无需停机窗口，直接执行 `PostgresWallet::migrate()` 的建索引与写锁耗时仅为毫秒级；但该耗时**仅在无锁竞争时成立**。即使 `entries` 为空表或仅有少量行，只要有并发事务（例如长事务、未提交写入、`idle in transaction` 或维护/备份任务）持有冲突锁，`0009` 的 `CREATE INDEX`（需 `SHARE` 锁）或更早迁移的 `ALTER TABLE`（需 `ACCESS EXCLUSIVE` 锁）仍会阻塞等锁，并使后续进入锁队列的读写请求排队堆积。因此，无论表大小，执行迁移前都应检查 `pg_stat_activity` / `pg_locks` 确认无阻塞长事务，并为迁移连接或迁移专用角色设置 `lock_timeout`（例如对迁移角色设置 `ALTER ROLE <migrator_role> SET lock_timeout = '5s'`，或在迁移任务的 `DATABASE_URL` 连接参数中追加 `options=-c%20lock_timeout%3D5000` / 使用 `PgConnectOptions::options([("lock_timeout", "5s")])`；必要时可配合 `statement_timeout` 限制单步总时长）。一旦取锁超时，PostgreSQL 返回 SQLSTATE `55P03`（`lock_not_available`）并回滚当前迁移事务，避免无限等锁与锁队列雪崩；排查并清理阻塞会话后再重试。
  - **大表或跨多版本升级的维护窗口预演**：`PostgresWallet::migrate()` 会从目标库 `_sqlx_migrations` 的当前实际版本起，顺序执行直至 `0009` 的**全部未执行迁移**，而不仅是 `0009`。若目标库停留在更早版本（如 `<= 0007`），中途迁移（例如 `0003`、`0005`、`0006` 的数据回填与 `ALTER TABLE`，以及 `0008` 的 `ALTER TABLE entries ADD COLUMN basis_id`）会获取比 `SHARE` 更强的 `ACCESS EXCLUSIVE` 锁（同时阻塞读与写）并可能扫描/回填历史行。若触发上述大表再评估阈值，或目标库需跨多个迁移版本升级，**不要只单测 `0009`**：应先在目标库查询 `SELECT version, success FROM _sqlx_migrations ORDER BY version;` 核实当前实际迁移版本，在同规模克隆库上从该实际版本**预演完整升级**（跑完从当前版本到 `0009` 的全部待执行迁移），按完整升级的总耗时与最高锁级别（仅停写或读写均摘流）确定维护窗口长度；在低峰期按预演结果摘流后，带着上述 `lock_timeout` 限制运行独立迁移任务完成升级再恢复流量。由于 `0001`–`0009` 各自都在独立的 `sqlx` 事务内执行，单步迁移若中途失败（含取锁超时）会自动回滚该步迁移，不会留下 `INVALID` 或半成品索引。
- **回滚策略（兼顾 `VersionMissing(9)` 与零数据丢失）**：
  - `0009` 只建索引、不改表结构与数据，但执行后会在 `_sqlx_migrations` 记录版本 `9`。`PostgresWallet::migrate()` 使用 `Migrator::with_migrations(migrations)` 且默认开启缺失版本校验（`ignore_missing = false`），因此库已执行 `0009` 后，只注册了 `0001`–`0008` 的旧二进制在启动时调用 `PostgresWallet::migrate()` 会返回 `PostgresError::Migrate`（内层 `sqlx::migrate::MigrateError::VersionMissing(9)`）；已启动未重启的旧实例读写表不受影响。
  - **推荐前滚（roll-forward）**：保持数据库、三个索引与 `_sqlx_migrations` 不变，用包含 `0009` 的版本前滚修复上层代码，数据零丢失且无滚动发布竞态。
  - **若必须回退旧二进制**：
    - 若部署已将迁移拆为独立任务、旧二进制启动不调用 `PostgresWallet::migrate()`：直接回退旧二进制即可，保留三个部分索引对旧查询完全无害，零数据丢失。
    - 若旧二进制启动必须调用 `PostgresWallet::migrate()`：仅可在停机维护窗口执行，并严格遵守以下顺序——**第一步（先封住所有重放入口）**：先停用、暂停或回退**全部**可能重放 `0009` 的迁移入口，不仅包括含 `0009` 的新版本应用实例，还包括独立迁移任务、`Job`/`CronJob`/`initContainer` 重试、CI/CD 发布流水线与部署钩子、自动拉起/扩缩容控制器等任何会运行含 `0009` 二进制并调用 `PostgresWallet::migrate()` 的入口，并检查 `pg_stat_activity` / `pg_locks` 确认当前无迁移会话运行或持有 `pg_advisory_lock`（否则删掉 `_sqlx_migrations` 的版本 `9` 记录后，仍存活或自动重试的迁移入口会立刻重放 `0009`、把索引与版本 `9` 再次写回，导致旧二进制继续触发 `VersionMissing(9)` 或在清理索引途中撞上 `42P07`）；**第二步**：在目标 schema 的非事务会话依次执行 `DROP INDEX CONCURRENTLY IF EXISTS entries_held_debit_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS entries_request_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS entries_credit_by_account;` 并核验当前 schema 的 `pg_indexes` 中三个索引均已删除；**第三步**：删除 `_sqlx_migrations` 中 `version = 9` 的记录并启动旧二进制，且在下次正式计划升级前保持所有含 `0009` 的迁移入口处于停用状态。**禁止**在未停用全部 `0009` 迁移入口或未删齐三个索引时删除 `_sqlx_migrations` 的版本 `9` 记录（未删齐索引会导致下次升级重跑不带 `IF NOT EXISTS` 的 `0009` 时因 `42P07` 持续失败）；**禁止**用升级前整库备份回档（会丢失升级后的充值、冻结与结算分录）。

## 0012 账本只追加保护

在 PostgreSQL 17 隔离库中验收。迁移保留已有数据，拒绝对 entries、credits、settlement_bases 执行 UPDATE、DELETE 和 TRUNCATE，SQLSTATE 为 55000。余额和冻结仍按原事务更新。历史差异须另行复核。保护不能替代角色隔离或外部存证。

安排维护窗口，先备份并核对所有读写组件使用的迁移清单。仅识别 0011 的旧程序可能在 SQLx 检查已登记的版本 12 时拒绝启动。仍需使用旧组件的测试库应先按部署说明单独在一个事务中应用 0012 的 SQL，不写入 SQLx 迁移表。所有组件兼容后再由新版 PostgresWallet::migrate 正式登记。升级前检查目标 schema 与同名函数和触发器，禁止手工编辑迁移历史。不能在已登记 12 的库中直接回退到只识别 11 的程序。

## 独立只读期间核账

在本仓库执行 `cargo build --offline --locked --bin billing-audit`。以获准读取全账的本地运营账户设置 `DATABASE_URL`，执行 `billing-audit FROM_MS UNTIL_MS`。起止参数是 UTC 毫秒的半开区间，终点不能晚于数据库当前时刻。可由外部调度器定期运行。命令使用同一只读、可重复读快照，读取所有账户，输出含账户和请求号，应作为财务资料保管。

输出按币种列期间借贷。wallets 包含每账户期初、发生、期末，当前余额、冻结、充值相关差额。pending 列当前未结的已知金额、欠款越限或用量待查。余额守恒与未决处理独立判断，`balanced=true` 仍须处理 pending。历史核对基于不可变分录，实存余额差额对照整个快照，不能由期末过滤掉后续分录。资金、收入侧没有账户号，按币种、单据类别、引用、毫秒和金额比较总额与条数，另核客户余额。无法区分在这些字段上完全相同的跨账户匿名对手分录。退出 0 表示守恒，2 表示有差额，1 表示读失败、无账户或参数错误。不要把退出 1 处理为零差异。命令不会自动调账。体量较大的账簿需评估全表扫描成本。

定时核账以首个窗口为基线。每次到期的 `tick` 或 `watch` 都按币种和借贷方向比较前期 `closing_totals` 与本期 `opening_totals`。两者都统计时间严格早于本期起点的分录条数和金额。迟到分录会使两者不等。旧快照缺少累计值也要复核。发生这两种情况时，本期 `continuous=false`、`balanced=false`，写入 `open` 后游标随同一事务推进，`tick` 退出 2。单次快照的账本守恒结果见 `ledger_balanced`。

用 `issues` 和 `show FROM_MS` 查看差异。按工单认领后，核对 `previous_closing_totals` 和 `opening_totals`，用只读命令重查受影响的历史期间并将更正报告附在工单中，再执行 `resolve FROM_MS TICKET`。复核仅写入 `recheck` 和处理状态，原始快照不变。迟到金额不计入发现当期的发生额。检测依赖分录只追加，而且必须有后续到期扫描。

## B08 原充值退款子账（默认关闭，仅隔离库）

现有 `PostgresWallet::migrate` 仍止于 0012。退款扩展不会随服务启动安装。它只处理已核实的内部指令和终态回执，不接收公网请求，不向渠道发起支付或退款。调用方须独立核对商户、测试或正式环境、原交易、金额、渠道签名与审批权限。不得直接把外部字段作为可信指令。

仅在 PostgreSQL 17 隔离库中，先执行原迁移，确保同一 schema 有 Console 的 `console_stripe_payments`、`console_stripe_events`，再显式调用 `PostgresWallet::install_refunds`。安装事务隔离于 SQLx 版本表。重复安装只接受扩展版本 1。测试以 `cargo test --locked --offline --workspace refund` 运行，`DATABASE_URL` 仅指向独立测试库。

- `refund_limit` 要求原充值已入账、支付事件存在、同账户和金额、原充值单号唯一、借贷分录相符。额度取原单扣除已退及在途后剩余金额与当前可用余额的较小者，最低为零。当前支付仅支持 USD，金额按整数纳美元存储，下取整至美分。CNY 示例仅在纯金额测试中核验，无币种转换。
- `reserve_refund` 锁定同一钱包余额行后复核额度和冻结合计。按全局退款单号、原支付、账户、金额、责任人和期限幂等。首次借可用、贷冻结，已有在途占用不再可花。期限为 Unix 毫秒。超时保留冻结并阻断验收。
- `finish_refund` 对照完整原指令。明确成功时借冻结、贷资金来源，明确失败时借冻结、贷可用，累计充值总额保持不变。渠道退款号、事件号均唯一。同终态重复通知不重复动账。状态未知、回执冲突或丢失时只查原单，不能推定失败或另开新单。

下列查询在同一只读快照内执行。版本必须为 1。按账户和币种核对分录、余额及未结项。`billing_refund_issues` 必须为空。新版 `billing-audit` 自动选择联合账本，报告当前在途和期间已退，源单异常、分录差异或逾期未决均阻断通过。

```sql
SELECT version FROM billing_refund_schema;
SELECT refund_id, account, currency, amount, owner, due_at, status, provider_ref, overdue
FROM billing_refund_status WHERE account=$1 AND credit_id=$2;
SELECT * FROM billing_refund_issues;
SELECT account_id, currency, account_kind,
       sum(CASE direction WHEN 'credit' THEN amount::numeric ELSE -amount::numeric END) AS net
FROM billing_wallet_journal WHERE account_id IS NOT NULL
GROUP BY account_id, currency, account_kind;
```

上线前还须升级 Router 的租约内写入入口、`relay-reconcile`、客户明细与渠道验签。旧读端只看 `entries` 和 `holds`，无法正确核对退款。新读端要联合 `billing_refund_expected` 校验退款双分录，把在途退款加入原有请求冻结合计。首次写入后禁止回退到仅识别旧账本的读端。发生异常时停止新申请，保留子账、原始回执和冻结，逐单复核后向前修复。

## B07 自营预付钱包冲正试验

仅在独立的 PostgreSQL 17 测试库中设置 `DATABASE_URL`，执行
`cargo test --locked --offline -p billing-postgres --lib reversal::`。
测试以真实钱包接口创建两个合成账户。两户各存入 USD 10，使用相同的请求号和密钥标识，各冻结 5、实扣 3，再各为另一单冻结 1。对第一户冲正 3 后，该户可用余额从 6 变为 9，第二户仍为 6。两户冻结各 1，累计充值各 10。金额在数据库中使用纳美元整数。

`crates/billing-postgres/src/reversal/migrations/reversal.sql` 仅由测试模块装入空的测试 schema。它位于默认迁移目录之外，服务代码没有冲正入口。只认合成账户和 `b07-local` 渠道。试验使用本地模拟的责任证明和审批单，未接支付、生产路由或真实运营审批。

- 用账户、原币、请求号和结算依据关联收入分录，逐行比对冻结、实扣及退回的差额。仅处理已结算、实扣大于零且未超过冻结的 USD 原单。拒绝使用冻结额替代实扣额。
- 责任证明须绑定结算依据及渠道，明确自营、机主应付为零且有证明编号。第三方机主、责任未知或缺少证明均拒绝。第三方机主分录及联动冲正仍待单独验收。
- 审批单固定操作人、事由、原单和金额。锁定账户余额后，原单最多冲正一次，允许一次部分冲正。重试原指令返回原回执状态，变更参数或换单重提均不得再次入账。事务内借记收入、贷记原钱包可用余额。原扣款、冻结和累计充值保持不变。

在同一只读快照内查询测试证据。前两项应为空。最后一项按原账户和币种检查冲正额及两侧金额。两侧之差应为零。

```sql
SELECT * FROM b07_drift;
SELECT * FROM b07_issues;
SELECT r.ticket,r.account,r.request,r.currency,r.original_entry,r.basis_id,r.amount,
       sum(e.amount) FILTER (WHERE e.direction='debit') AS revenue_debit,
       sum(e.amount) FILTER (WHERE e.direction='credit') AS available_credit
FROM b07_receipts r JOIN b07_entries e USING(ticket)
GROUP BY r.ticket;
```

现有 `billing-audit`、Router 核账、客户账单和密钥限额统计没有读取试验子账。禁止把此脚本应用到业务库或与 B08 退款试验共用同一 schema。上线前需补齐生产授权、责任核实、所有读端核账以及异常处理，再重新验收。

## B08、B10 退款与汇率独立验收

只对新建的本机 PostgreSQL 17 测试库设置 `DATABASE_URL`，执行
`cargo test --locked --offline -p billing-postgres --lib wallet::refund::tests`。
每个用例使用独立 schema，测试脚本位于 `src/wallet/refund/tests/migrations`，不会参与服务迁移。退款子账仍须显式安装。所有单号、签名、汇率和资金都是合成数据。

- B08 使用真实 USD 钱包及退款子账。模拟写入端按连接标识和到期时间在提交时核对租约，覆盖无租约、过期、事务内失效。结算失败时分录、余额、回执和事件一并回滚。
- 合成通知按时间戳和原始字节验签，固定向量另用 Python 标准库 HMAC-SHA256 计算。校验商户、模式、客户、充值、退款单、币种和金额。相同通知并发提交 12 次只记一次。客户按账户、支付号、退款号联合查单，仅返回明细白名单字段。
- CNY 演练按分记账。充值 100，已退 60，在途 30，拒绝再退 20 或 10.01。两笔 10 争用剩余额度时只准一笔。另测可用余额低于原充值剩余额度。每笔操作检查借贷守恒。
- B10 用报价来源、观察时刻和失效时刻拒绝依赖过期或未生效汇率的新采购。退款 CNY 54，原汇率 7.20 与退款日 7.50 分别折算为 USD 7.50 和 7.20。净额 USD 7.18，汇差 −0.30，未核销 0.02。原币分录保持不变。
- 回滚只关闭 CNY 新单。老单冻结 72 后仍可停费实扣 18、释放 54、退款 54、按原币查账。真实 USD 钱包中的 78 可用、7 请求冻结、12 在途退款和 3 历史实扣，在升级前、升级后、回滚后和老单履约后逐项比对。

在回滚用例的 schema 内，以只读快照回查。四个阶段应只有一份不同的 USD 快照，最后一项应为空。

```sql
SELECT * FROM fx_gate ORDER BY at;
SELECT * FROM fx_quotes ORDER BY observed;
SELECT * FROM fx_balances;
SELECT * FROM fx_reconciliation;
SELECT array_agg(phase ORDER BY phase), count(DISTINCT snapshot) FROM usd_evidence;
SELECT payment, ref, action FROM fx_legs GROUP BY payment, ref, action HAVING sum(delta)<>0;
```

租约、通知、客户查询和 CNY 子账均为测试夹具。未开放 CNY 充值、采购或退款接口。真实 Router 写入与核账、登录态客户查询、真实渠道通知及资金验证仍需另行验收。
