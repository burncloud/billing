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

1. **当前未开卖、表规模极小**：现阶段新部署为空表、现有开发/测试库 `entries` 行数极小，在**无锁竞争**的前提下三个部分索引的建索引与写锁耗时仅为毫秒级，不需要为在线建索引引入额外复杂度（若存在并发长事务或未提交写入，锁等待仍会阻塞建索引及后续写入，见下方「停机窗口与回滚」中的锁等待限制说明）。
2. **对已执行 `0009` 的库没有收益**：普通 `CREATE INDEX` 与 `CREATE INDEX CONCURRENTLY` 产出的 B-tree 索引结构及运行时查询性能一致；已执行过 `0009` 的库三个索引已经存在，新增 `0010` 重建没有必要。
3. **对尚未执行 `0009` 的库，新增 `0010` 仍绕不开 `0009`**：已合并的 `0001`–`0009` 不可回溯修改，`PostgresWallet::migrate()` 按版本号顺序执行（`0008 -> 0009 -> 0010`），因此新增 `0010` 无法避免 `0009` 本身的普通 `CREATE INDEX` 写锁。

### `CONCURRENTLY` 与 `sqlx` 默认迁移事务的冲突及处理方案

- **冲突根因**：
  1. PostgreSQL 禁止在事务块内执行 `CREATE INDEX CONCURRENTLY` 或 `DROP INDEX CONCURRENTLY`（报错 SQLSTATE `25001`：`cannot run inside a transaction block`）。
  2. `billing-postgres`（`sqlx = "=0.9.1"`）在 `crates/billing-postgres/src/wallet.rs` 的 `migrations()` 中为 `0001`–`0009` 全部传入 `Migration::new(..., false)`（`no_tx = false`），`Migrator::with_migrations(migrations).run(pool)` 默认把每条迁移包在 `BEGIN ... COMMIT` 事务中执行；直接把 `CONCURRENTLY` 写进默认迁移必然失败。
  3. 即使在未来新编号迁移中将 `no_tx` 设为 `true`，`sqlx-postgres 0.9.1` 仍通过单次 `conn.execute(migration.sql)` 把整份 SQL 发往服务端；PostgreSQL 简单查询协议对**多条语句拼成的同一查询串**仍会启用隐式事务块，因此单份迁移里写多条 `CREATE INDEX CONCURRENTLY` 依然会触发 `25001`。此外，`no_tx = true` 时建索引与写 `_sqlx_migrations` 不在同一事务内：若建索引中途失败留下 `INVALID` 索引（`pg_index.indisvalid = false`），不能靠 `IF NOT EXISTS` 自动重试——`IF NOT EXISTS` 会跳过已存在的坏索引并把迁移标为成功，导致静默缺失有效索引。同时 `Migrator` 在整个 `migrate()` 期间持库级会话咨询锁（`pg_advisory_lock`），在应用启动路径里对大表跑在线建索引会阻塞其他副本启动并可能触发探针超时。
- **未来需要在线建索引时的处理方案（针对 `>= 0010` 的新索引或大表维护）**：
  1. **首选拆出独立迁移任务或运维带外执行**：将大表在线建索引从应用启动热路径拆离，或在非事务 `psql` 会话中显式指定目标 schema（`<target_schema>`）逐条执行 `CREATE INDEX CONCURRENTLY <index_name> ON <target_schema>.<table> (...)`；每条执行后按 `pg_namespace.nspname = '<target_schema>'` 查询 `pg_index` 核验 `indisvalid = true AND indisready = true`；若失败留下 `INVALID` 索引，先在非事务会话执行完整限定名的 `DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.<index_name>;` 清理后再重试。
  2. **若必须纳入 `sqlx` 迁移（仅限全新编号 `>= 0010`）**：在 `Migration::new(..., true)` 显式启用 `no_tx = true`，**每份迁移文件严格只放一条 SQL 语句**（不把多条 `CONCURRENTLY` 或其他 DDL 混在同文件），并在独立的一次性迁移作业中执行、配合部署前后的 `pg_index.indisvalid` 巡检；不要把 `IF NOT EXISTS` 当作 `INVALID` 索引的自动自愈手段。
  3. **注意与 `0009` 的交互**：`0009_statement_indexes.sql` 中的 `CREATE INDEX` 不带 `IF NOT EXISTS`。对尚未跑过 `0009` 的库，**不得**先在带外手工创建这三条同名索引再跑 `PostgresWallet::migrate()`，否则 `0009` 会因 `42P07`（索引已存在）失败。

### 何时需要重新评估

出现以下任一情况时，必须重新评估并在合入或升级前制定在线方案或维护窗口：

1. **存在停留在 `<= 0008` 的存量大库待升级到 `0009`**：上线或开卖前，先按下方预检方法核查目标库 `_sqlx_migrations` 的当前实际版本（尚未建表的全新空库见下方处理）；若任意未执行 `0009` 的目标库 `entries`（或待执行迁移涉及的 `holds` 等表）行数达到 `>= 100,000` 行、表体积 `>= 100 MB`，或按目标库实际迁移版本在预演环境实测**完整升级至 `0009`** 的总锁表/写锁耗时 `> 1 秒`，不得在业务高峰期直接启动调用 `migrate()`，须按下方停机窗口执行。
2. **开卖后在热表新增索引（`>= 0010`）**：当 `entries`、`holds`、`balances`、`settlement_bases` 任一表达到 `>= 100,000` 行或实测普通 `CREATE INDEX` 写锁超过 `1 秒` 时，后续新增索引迁移不得再默认走事务内普通 `CREATE INDEX`，须改走上述在线建索引处理方案。
3. **上线后 `0009` 索引膨胀需重建**：由运维直接在非事务会话对目标 schema 显式执行完整限定名的 `REINDEX INDEX CONCURRENTLY <target_schema>.<index_name>;` 维护，不改 `0009` 也不新增应用迁移。

### 停机窗口与回滚

- **停机窗口（针对尚未执行 `0009` 的库升级）**：
  - **空表或小表的无锁竞争前提与锁等待限制**：当前未开卖的空表或小表在**无锁竞争**的前提下无需停机窗口，直接执行 `PostgresWallet::migrate()` 的建索引与写锁耗时仅为毫秒级；但该耗时**仅在无锁竞争时成立**。即使 `entries` 为空表或仅有少量行，只要有并发事务（例如长事务、未提交写入、`idle in transaction` 或维护/备份任务）持有冲突锁，`0009` 的 `CREATE INDEX`（需 `SHARE` 锁）或更早迁移的 `ALTER TABLE`（需 `ACCESS EXCLUSIVE` 锁）仍会阻塞等锁，并使后续进入锁队列的读写请求排队堆积。因此，无论表大小，执行迁移前都应检查 `pg_stat_activity` / `pg_locks` 确认无阻塞长事务，并为迁移连接或迁移专用角色设置 `lock_timeout`（例如对迁移角色设置 `ALTER ROLE <migrator_role> SET lock_timeout = '5s'`，或在迁移任务的 `DATABASE_URL` 连接参数中追加 `options=-c%20lock_timeout%3D5000` / 使用 `PgConnectOptions::options([("lock_timeout", "5s")])`；必要时可配合 `statement_timeout` 限制单步总时长）。一旦取锁超时（或触发 `statement_timeout`），PostgreSQL 返回 SQLSTATE `55P03`（`lock_not_available`）或 `57014`（`query_canceled`）并回滚当前迁移事务，避免无限等锁与锁队列雪崩；**重试前**除排查并清理业务阻塞会话外，还必须先关闭失败迁移任务的连接池（或停止/退出该失败迁移进程），并在 `pg_stat_activity` / `pg_locks`（`locktype = 'advisory'`）核查确认无残留会话仍持有 `sqlx` 的库级会话咨询锁（`pg_advisory_lock`）；若仍有会话持锁未释放，先通过 `SELECT pg_terminate_backend(<pid>);` 结束该会话后再重试（`pg_advisory_lock` 属于会话级锁而非事务级锁，不会随事务回滚自动释放；若失败路径未能解锁或连接池保活原连接，直接重试会被原迁移锁阻塞）。
  - **大表或跨多版本升级的维护窗口预演**：`PostgresWallet::migrate()` 会从目标库 `_sqlx_migrations` 的当前实际版本起，顺序执行直至 `0009` 的**全部未执行迁移**，而不仅是 `0009`。若目标库停留在更早版本（如 `<= 0007`），中途迁移（例如 `0003`、`0005`、`0006` 的数据回填与 `ALTER TABLE`，以及 `0008` 的 `ALTER TABLE entries ADD COLUMN basis_id`）会获取比 `SHARE` 更强的 `ACCESS EXCLUSIVE` 锁（同时阻塞读与写）并可能扫描/回填历史行。若触发上述大表再评估阈值，或目标库需跨多个迁移版本升级，**不要只单测 `0009`**：应先在目标库执行预检（下文 `<target_schema>` 为与 `entries` 相同的目标 schema）——先查 `SELECT current_database(), current_schemas(false), to_regclass('<target_schema>._sqlx_migrations') AS target_migrations, (SELECT n.nspname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = to_regclass('_sqlx_migrations')) AS resolved_schema;` 确认连对目标库与目标 `search_path`，且无限定名 `_sqlx_migrations` 实际解析到的 `resolved_schema` 正是目标 schema（`resolved_schema = '<target_schema>'` 且 `target_migrations IS NOT NULL`，避免命中 `search_path` 中其他 schema 的同名表），再以完整限定名查询 `SELECT version, success FROM <target_schema>._sqlx_migrations ORDER BY version;` 核实当前实际迁移版本（若对全新库直接查询该表，会因迁移表尚未创建而报 SQLSTATE `42P01`：`relation "<target_schema>._sqlx_migrations" does not exist` 或 `relation "_sqlx_migrations" does not exist`）。若 `resolved_schema` 非空但与 `<target_schema>` 不一致，不得直接读表或判定版本，须先修正连接/角色的 `search_path` 并重新核对；遇到 `target_migrations IS NULL` 或 `42P01` 时，不要直接按空库跳过核查，应先核实当前库名、`search_path` 及 `<target_schema>` 下不存在未纳管的 `entries`、`holds`、`balances` 等业务表；**已确认是全新空库**（或 `<target_schema>._sqlx_migrations` 存在但为 0 行且无冲突业务表）的，应按未初始化状态**从 `0001` 开始预演**（跑完 `0001`–`0009` 全部迁移）；若表中存在 `success = false` 的未完成记录，须先排查修复后再升级。确认当前实际版本后，在同规模克隆库上从该实际版本**预演完整升级**（跑完从当前版本到 `0009` 的全部待执行迁移），按完整升级的总耗时与最高锁级别（仅停写或读写均摘流）确定维护窗口长度；在低峰期按预演结果摘流后，带着上述 `lock_timeout` 限制运行独立迁移任务完成升级再恢复流量。由于 `0001`–`0009` 各自都在独立的 `sqlx` 事务内执行，单步迁移若中途失败（含取锁超时）会自动回滚该步迁移，不会留下 `INVALID` 或半成品索引；但在重试前同样须按上条关闭失败任务的连接池或结束仍持有 `pg_advisory_lock` 的会话。
- **回滚策略（兼顾 `VersionMissing(9)` 与零数据丢失）**：
  - `0009` 只建索引、不改表结构与数据，但执行后会在 `_sqlx_migrations` 记录版本 `9`。`PostgresWallet::migrate()` 使用 `Migrator::with_migrations(migrations)` 且默认开启缺失版本校验（`ignore_missing = false`），因此库已执行 `0009` 后，只注册了 `0001`–`0008` 的旧二进制在启动时调用 `PostgresWallet::migrate()` 会返回 `PostgresError::Migrate`（内层 `sqlx::migrate::MigrateError::VersionMissing(9)`）；已启动未重启的旧实例读写表不受影响。
  - **推荐前滚（roll-forward）**：保持数据库、三个索引与 `_sqlx_migrations` 不变，用包含 `0009` 的版本前滚修复上层代码，数据零丢失且无滚动发布竞态。
  - **若必须回退旧二进制**：
    - 若部署已将迁移拆为独立任务、旧二进制启动不调用 `PostgresWallet::migrate()`：直接回退旧二进制即可，保留三个部分索引对旧查询完全无害，零数据丢失。
    - 若旧二进制启动必须调用 `PostgresWallet::migrate()`：仅可在停机维护窗口执行，并严格遵守以下原则与顺序——**原则（不依赖 `search_path`）**：回滚、中途失败后的重试、放弃回滚后的补建清理以及核验都**只针对目标 schema**（下文记为 `<target_schema>`，与 `entries` 同 schema），所有删索引、补建清理、删除迁移记录和系统目录核验均须显式写出 `<target_schema>` 限定名或按 `<target_schema>` 过滤，**不依赖 `search_path`**（否则目标 schema 中某个索引已删掉后重跑不带 schema 前缀的短名 `DROP INDEX`，会沿 `search_path` 误删后续其他 schema 里的同名索引，且只看目标 schema 的核验发现不了这种误删；不限定 schema 的 `DELETE FROM _sqlx_migrations` 也可能误删其他 schema 的迁移记录）。**第一步（先封住所有重放入口）**：先停用、暂停或回退**全部**可能重放 `0009` 的迁移入口，不仅包括含 `0009` 的新版本应用实例，还包括独立迁移任务、`Job`/`CronJob`/`initContainer` 重试、CI/CD 发布流水线与部署钩子、自动拉起/扩缩容控制器等任何会运行含 `0009` 二进制并调用 `PostgresWallet::migrate()` 的入口，并检查 `pg_stat_activity` / `pg_locks` 确认当前无迁移会话运行或持有 `pg_advisory_lock`（否则删掉 `<target_schema>._sqlx_migrations` 的版本 `9` 记录后，仍存活或自动重试的迁移入口会立刻重放 `0009`、把索引与版本 `9` 再次写回，导致旧二进制继续触发 `VersionMissing(9)` 或在清理索引途中撞上 `42P07`）；**第二步（设超时按目标 schema 完整限定名删索引，中途失败保留版本 `9`）**：`DROP INDEX CONCURRENTLY` 仍会等待现存事务（含只读长查询、`idle in transaction` 会话等）结束并获取表/索引锁，可能被现存事务挡住而长时间挂起。执行前先排查并清理 `pg_stat_activity` / `pg_locks` 中的阻塞事务，在非事务会话显式设置超时（例如 `SET lock_timeout = '5s'; SET statement_timeout = '30s';`），再依次执行完整限定名的 `DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_held_debit_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_request_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_credit_by_account;`，并仅针对目标 schema 核验（查询 `pg_indexes` 中 `schemaname = '<target_schema>'`，并结合 `pg_class` / `pg_index` / `pg_namespace` 中 `nspname = '<target_schema>'`）确认三个索引均已完全删除（无任何残留，含 `INVALID` 索引）。**若删索引中途任何一步超时或失败，必须保留 `<target_schema>._sqlx_migrations` 中的版本 `9`（不得提前删除）**：先清理阻塞事务，再继续用完整限定名重新执行上述 `DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_held_debit_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_request_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_credit_by_account;`（严禁改用不带 schema 前缀的短名），直至在 `<target_schema>` 核验三个索引全部删净；若中途决定放弃回滚、继续留在 `0009`，同样保留 `<target_schema>._sqlx_migrations` 中的版本 `9`，并在恢复流量前仅针对 `<target_schema>`（按 `pg_namespace.nspname = '<target_schema>'` 核查）找出已删除或处于 `pg_index.indisvalid = false` 的索引，先对残留 `INVALID` 索引执行完整限定名的 `DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.<index_name>;`（即 `<target_schema>.entries_held_debit_by_account`、`<target_schema>.entries_request_by_account`、`<target_schema>.entries_credit_by_account` 中对应项）清理，再按 `0009_statement_indexes.sql` 定义在 `<target_schema>.entries` 上执行 `CREATE INDEX CONCURRENTLY <index_name> ON <target_schema>.entries ...` 补建，并在 `<target_schema>` 核验三个索引均为 `indisvalid = true AND indisready = true` 恢复完整。**第三步**：仅在确认全部 `0009` 迁移入口已停用且 `<target_schema>` 中三个索引已全部删净后，才执行 `DELETE FROM <target_schema>._sqlx_migrations WHERE version = 9;` 删除目标 schema 的版本 `9` 记录并启动旧二进制，且在下次正式计划升级前保持所有含 `0009` 的迁移入口处于停用状态。**禁止**在未停用全部 `0009` 迁移入口、未删齐 `<target_schema>` 中三个索引或删索引中途失败时删除 `<target_schema>._sqlx_migrations` 的版本 `9` 记录（未删齐或残留 `INVALID` 索引会导致下次升级重跑不带 `IF NOT EXISTS` 的 `0009` 时因 `42P07` 持续失败）；**禁止**用升级前整库备份回档（会丢失升级后的充值、冻结与结算分录）。
