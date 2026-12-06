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

**部署前提（单 schema）**：`billing` 只支持单 schema 部署（下文目标 schema 记为 `<target_schema>`）。迁移连接和服务连接都必须把 `search_path` 固定为仅包含 `<target_schema>`，不能包含其他 schema（包括 `"$user"` 回退或额外的 `public`）。不满足该前提的部署不在本文档支持范围内，须先改好配置再升级或回滚。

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
  1. **首选拆出独立迁移任务或运维带外执行**：将大表在线建索引从应用启动热路径拆离，或在非事务 `psql` 会话中逐条执行 `CREATE INDEX CONCURRENTLY <index_name> ON <target_schema>.<table> (...)`；每条执行后在 `<target_schema>` 查 `pg_index` 核验 `indisvalid = true AND indisready = true`；若失败留下 `INVALID` 索引，先在非事务会话执行 `DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.<index_name>;` 清理后再重试。
  2. **若必须纳入 `sqlx` 迁移（仅限全新编号 `>= 0010`）**：在 `Migration::new(..., true)` 显式启用 `no_tx = true`，**每份迁移文件严格只放一条 SQL 语句**（不把多条 `CONCURRENTLY` 或其他 DDL 混在同文件），并在独立的一次性迁移作业中执行、配合部署前后的 `pg_index.indisvalid` 巡检；不要把 `IF NOT EXISTS` 当作 `INVALID` 索引的自动自愈手段。
  3. **注意与 `0009` 的交互**：`0009_statement_indexes.sql` 中的 `CREATE INDEX` 不带 `IF NOT EXISTS`。对尚未跑过 `0009` 的库，**不得**先在带外手工创建这三条同名索引再跑 `PostgresWallet::migrate()`，否则 `0009` 会因 `42P07`（索引已存在）失败。

### 何时需要重新评估

出现以下任一情况时，必须重新评估并在合入或升级前制定在线方案或维护窗口：

1. **存在停留在 `<= 0008` 的存量大库待升级到 `0009`**：上线或开卖前，先按下方「前提核验清单」完成盘点与核验并确认 `<target_schema>._sqlx_migrations` 的当前实际版本（全新空库见下方处理）；若任意未执行 `0009` 的目标库 `entries`（或待执行迁移涉及的 `holds` 等表）行数达到 `>= 100,000` 行、表体积 `>= 100 MB`，或按实际版本预演**完整升级至 `0009`** 的总锁表/写锁耗时 `> 1 秒`，不得在业务高峰期直接启动调用 `migrate()`，须按下方停机窗口执行。
2. **开卖后在热表新增索引（`>= 0010`）**：当 `entries`、`holds`、`balances`、`settlement_bases` 任一表达到 `>= 100,000` 行或实测普通 `CREATE INDEX` 写锁超过 `1 秒` 时，后续新增索引迁移不得再默认走事务内普通 `CREATE INDEX`，须改走上述在线建索引处理方案。
3. **上线后 `0009` 索引膨胀需重建**：由运维在非事务会话执行 `REINDEX INDEX CONCURRENTLY <target_schema>.<index_name>;` 维护，不改 `0009` 也不新增应用迁移。

### 前提核验清单

升级、回滚以及任何失败重试开始前，都必须先按顺序完成以下三步核验；任意一步未通过就立即停下，由人工先归并或修复，**不得当作全新库，也不得继续升级、删索引或修改迁移记录**：

1. **全库对象盘点（不受 `search_path` 影响）**：先确认 `SELECT current_database();` 为目标库，再用系统目录列出整个数据库所有 schema 下的迁移表与 6 张业务表：
   ```sql
   SELECT n.nspname, c.relname, c.relkind
   FROM pg_catalog.pg_class c
   JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relname IN ('_sqlx_migrations','balances','holds','entries','model_prices','credits','settlement_bases')
   ORDER BY c.relname, n.nspname;
   ```
   **仅以下两种结果允许继续**：
   - **已有库**：上述对象全部只出现在 `<target_schema>`（`relkind = 'r'`，无任何对象落在其他 schema 或在多个 schema 中重复），且齐备程度与第 3 步查出的已成功应用版本完全一致（从 `0008`/`0009` 升级或回滚时迁移表与全部 6 张业务表共 7 个对象须全部齐备；若升级停留在更早版本 `<= 0007` 的库，则须与对应版本的应建表集合完全吻合：`0001` 为 `balances`/`holds`/`entries`，`0002` 新增 `model_prices`，`0004` 新增 `credits`，`0008` 新增 `settlement_bases`）。
   - **全新空库（仅限首次升级，不适用于回滚）**：整个数据库所有 schema 中这 7 个对象**一个都没有**（查询返回 0 行）。

   凡是对象分散在其他 schema、同一对象在多个 schema 中重复出现，或只有一部分对象存在（如仅有业务表无迁移表、仅有迁移表无业务表，或缺表/多表与已应用版本不匹配），都必须立即停下由人工先归并或修复，**不得当作全新库、也不得继续升级或回滚**。
2. **迁移连接与实际服务连接双端核验**：分别在**迁移连接**（回滚时为待启动旧版的迁移连接）与**实际服务连接**上执行以下两条查询：
   ```sql
   SELECT current_database(),
          current_setting('search_path') AS search_path,
          current_schemas(false) AS active_schemas,
          current_schema() AS default_schema;

   SELECT rel,
          (SELECT n.nspname
           FROM pg_catalog.pg_class c
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
           WHERE c.oid = pg_catalog.to_regclass(rel)) AS resolved_schema
   FROM unnest(ARRAY['_sqlx_migrations','balances','holds','entries','model_prices','credits','settlement_bases']) AS rel;
   ```
   两边的结果必须**完全一致**，且均满足：`current_database()` 为目标库、`search_path` 仅含 `<target_schema>`（无其他 schema、无 `"$user"` 回退或额外 `public`）、`active_schemas = ARRAY['<target_schema>']`、`default_schema = '<target_schema>'`，且业务表与 `_sqlx_migrations` 的解析位置 `resolved_schema` 与第 1 步全库盘点一致（已有库中所有已存在对象均解析为 `'<target_schema>'`，不得出现 `NULL` 或其他 schema；全新空库均为 `NULL`）。**任一项不满足或两边结果不一致，立即停下。**
3. **迁移表记录核验（已有库必查）**：在迁移连接上执行 `SELECT version, success FROM <target_schema>._sqlx_migrations ORDER BY version;`。若迁移表存在但**没有任何记录（0 行）同时库中存在业务表**，必须立即停下（不得当作全新库、也不得升级或回滚）；若存在 `success = false` 记录，或已应用版本与第 1 步查出的表集合不匹配，同样立即停下排查修复。

### 停机窗口与回滚

- **停机窗口（针对尚未执行 `0009` 的库升级）**：
  - **空表或小表的无锁竞争前提与锁等待限制**：当前未开卖的空表或小表在**无锁竞争**时无需停机窗口，直接执行 `PostgresWallet::migrate()` 耗时仅为毫秒级；但只要有并发长事务、未提交写入、`idle in transaction` 或备份持有冲突锁，`0009` 的 `CREATE INDEX`（`SHARE` 锁）或更早迁移的 `ALTER TABLE`（`ACCESS EXCLUSIVE` 锁）仍会等锁并阻塞后续请求。因此无论表大小，迁移前都应先通过上方「前提核验清单」、检查 `pg_stat_activity` / `pg_locks` 确认无阻塞长事务，并为迁移连接设置 `lock_timeout`（如 `ALTER ROLE <migrator_role> SET lock_timeout = '5s'`、`DATABASE_URL` 追加 `options=-c%20lock_timeout%3D5000` 或 `PgConnectOptions::options([("lock_timeout", "5s")])`，可配合 `statement_timeout`）。取锁超时或语句超时会返回 `55P03` / `57014` 并回滚当前迁移事务；**重试前**除重新通过「前提核验清单」并清理阻塞会话外，还须先关闭失败迁移任务的连接池（或停止该进程），并核查 `pg_locks`（`locktype = 'advisory'`）确认无残留会话持有 `sqlx` 的会话级 `pg_advisory_lock`（该锁不随事务回滚释放，若有残留则用 `SELECT pg_terminate_backend(<pid>);` 结束后再重试）。
  - **版本核实与大表/跨多版本升级预演**：先完成上方「前提核验清单」——若清单确认为全新空库，从 `0001` 开始预演（跑完 `0001`–`0009`）；若为已有库，以清单第 3 步查出的 `<target_schema>._sqlx_migrations` 当前实际版本为准。`PostgresWallet::migrate()` 会从当前版本顺序执行至 `0009` 的全部未执行迁移（`0003`、`0005`、`0006`、`0008` 含 `ACCESS EXCLUSIVE` 锁与回填），触发大表阈值或需跨多版本升级时，须在同规模克隆库上从当前实际版本**预演完整升级**，按总耗时与最高锁级别确定维护窗口，低峰期带 `lock_timeout` 运行独立迁移任务完成升级再恢复流量。`0001`–`0009` 各自在独立 `sqlx` 事务内执行，单步失败会自动回滚，不留 `INVALID` 索引；重试前同样按上条重新通过「前提核验清单」并清理连接池与残留 `pg_advisory_lock`。
- **回滚策略（兼顾 `VersionMissing(9)` 与零数据丢失）**：
  - `0009` 只建索引、不改表结构与数据，但执行后会在 `_sqlx_migrations` 记录版本 `9`。`PostgresWallet::migrate()` 使用 `Migrator::with_migrations(migrations)` 且默认开启缺失版本校验（`ignore_missing = false`），因此库已执行 `0009` 后，只注册了 `0001`–`0008` 的旧二进制在启动时调用 `PostgresWallet::migrate()` 会返回 `PostgresError::Migrate`（内层 `sqlx::migrate::MigrateError::VersionMissing(9)`）；已启动未重启的旧实例读写表不受影响。
  - **推荐前滚（roll-forward）**：保持数据库、三个索引与 `_sqlx_migrations` 不变，用包含 `0009` 的版本前滚修复上层代码，数据零丢失且无滚动发布竞态。
  - **若必须回退旧二进制**：
    - 若部署已将迁移拆为独立任务、旧二进制启动不调用 `PostgresWallet::migrate()`：直接回退旧二进制即可，保留三个部分索引对旧查询完全无害，零数据丢失。
    - 若旧二进制启动必须调用 `PostgresWallet::migrate()`：仅可在停机维护窗口执行，并严格按以下顺序操作：
      1. **通过「前提核验清单」（回滚及每次重试开头必做）**：先按上方「前提核验清单」完成全库盘点、双连接核验与迁移记录核验，并确认属于已有库（全部 7 个对象齐备于 `<target_schema>` 且 `<target_schema>._sqlx_migrations` 存在 `version = 9, success = true`）。**盘点未通过、迁移记录异常或双连接不一致时立即停下，不得删索引、不得改迁移记录。** 通过后下文所有操作均显式使用该 `<target_schema>` 限定名。
      2. **封住所有重放入口**：停用、暂停或回退全部会运行含 `0009` 二进制并调用 `PostgresWallet::migrate()` 的入口（应用实例、独立迁移任务、`Job`/`CronJob`/`initContainer` 重试、CI/CD 发布钩子、自动拉起/扩缩容控制器），并查 `pg_stat_activity` / `pg_locks` 确认当前无迁移会话运行或持有 `pg_advisory_lock`。
      3. **设超时删索引并核验（中途失败保留版本 `9`）**：清理 `pg_stat_activity` / `pg_locks` 中的阻塞事务（`DROP INDEX CONCURRENTLY` 会等待现存事务含只读长查询与 `idle in transaction`）；在连同一目标库的非事务 `psql` 会话设置超时（如 `SET lock_timeout = '5s'; SET statement_timeout = '30s';`），依次执行 `DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_held_debit_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_request_by_account;`、`DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.entries_credit_by_account;`，并查 `pg_catalog.pg_class` / `pg_catalog.pg_index` / `pg_catalog.pg_namespace`（`nspname = '<target_schema>'`）确认三个索引全部删净（无任何残留，含 `INVALID` 索引）。**若中途超时或失败，保留 `<target_schema>._sqlx_migrations` 中的版本 `9`**：重试时先重新通过第 1 步「前提核验清单」（未通过或双连接不一致时不得删索引、不得改迁移记录）并清理阻塞事务，再重跑上述三条 `<target_schema>.*` 删索引语句直至删净；若中途放弃回滚、留在 `0009`，同样保留版本 `9`，先重新通过「前提核验清单」，再在 `<target_schema>` 中查出已删或 `indisvalid = false` 的索引，先用 `DROP INDEX CONCURRENTLY IF EXISTS <target_schema>.<index_name>;` 清理 `INVALID` 残留，再按 `0009_statement_indexes.sql` 在 `<target_schema>.entries` 上用 `CREATE INDEX CONCURRENTLY` 补建并核验 `indisvalid = true AND indisready = true`。
      4. **删除版本 `9` 并启动旧二进制**：仅在通过「前提核验清单」、确认全部 `0009` 入口已停用且 `<target_schema>` 中三个索引已删净后，执行 `DELETE FROM <target_schema>._sqlx_migrations WHERE version = 9;` 并启动旧二进制，下次正式升级前保持所有 `0009` 入口停用。**禁止**在核验未通过、未停用入口、未删齐索引或删索引中途失败时删除版本 `9`（下次重跑不带 `IF NOT EXISTS` 的 `0009` 会触发 `42P07`）；**禁止**用升级前整库备份回档（会丢失升级后的充值、冻结与结算分录）。
