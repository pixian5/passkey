# 本地存储 Revision 乐观并发锁与多端一致性

## 历史恢复也必须提交确认时读取的 Revision

- 【待 Chromium CI 验证】用户打开恢复确认框后，其他标签页可能先写入。恢复请求携带打开确认框时的 `expectedRevision`；后端以 `LOCAL_CHANGED` 拒绝旧恢复，页面应保留新状态，不得覆盖对方提交。
- 复用已有业务写入 Revision/CAS（比较并交换）契约，避免新增历史专属锁。浏览器测试应在确认框打开期间通过第二个客户端写入，再确认恢复请求被拒绝。
- 出处：[本轮实施记录](../docs/20261217-2159-部署历史恢复与性能验收-GPT-6.md)。

## 共享恢复点回收

预算按文件去重，保底判断按可恢复的直接状态数。删除最早的撤销记录后，其完整文件仍可能被快照、重做或增量引用。[验证记录](../docs/20261215-1817-增量历史存储与恢复验收-GPT-6.md)

归纳三端（Chrome/Firefox/Safari 浏览器扩展、Tauri 桌面端、Pass Web Docker 容器）在本地数据存储与并发写操作时的版本自增、乐观比较交换（CAS, Compare-And-Swap）及并发冲突防护经验。

> 2026-12-12 复核：下文是守卫接口与目标契约，不能据此宣称所有 RPC 已透传期望版本。Tauri 同步仍在事务内比较完整 payload，Web 网络提交仍比较 worker 创建时的完整数据；普通写命令未统一要求调用方携带 `expectedRevision`。本轮补齐 Tauri 同步、导入和撤销/恢复整体写入的业务版本递增；跨进程与多管理页的完整 revision 契约仍需专项推进。

---

## 1. 本地并发写冲突与静默覆盖

### 现象 / 触发条件
- 浏览器中多标签页同时打开 Pass Web 或 Chrome Web 管理页，或在桌面端通过多窗口 / 异步操作（如后台同步任务与前台手动编辑同时保存）修改账号或排序。
- 较晚触发的保存因基于旧快照写入，静默覆盖了前一个保存的修改，产生“修改丢失”假象。

### 根因
- 过去仅在远端同步协议中依赖 `revision` / `ETag` 进行 CAS 校验，而本地存储（Tauri SQLite、Pass Web 加密文件）在调用全量写入事务时缺少本地层面的业务版本递增与断言机制。
- 浏览器扩展早期已在 IndexedDB `STORE_COLLECTIONS` 中实现了 `businessRevision` 自增与 `LOCAL_CHANGED` 抛错校验，但 Tauri 与 Pass Web 本地持久化未对齐此契约。

### 正确做法【已验证】
1. **统一业务版本字段**：
   - 三端本地状态统一维护 `businessRevision: i64`（或 JS 数字类型）。
   - 初始化或空库时业务版本初始值为 `0`。
2. **写操作原子递增**：
   - 只要写操作涉及账号（accounts）、文件夹（folders）、排序（all_regular_order / folder_order）或通行密钥（passkeys），必须在底层写入事务内递增当前业务版本（`rev + 1`）。
   - 仅写配置或纯辅助状态（如 device_name、window_state）不递增业务版本。
3. **带期望版本的守卫保存（Guard Save）**：
   - 写入接口提供可选的 `expected_revision: Option<i64>` 参数。
   - 若传入期望版本且当前存储版本与期望版本不一致，立即回滚事务并返回 `LOCAL_CHANGED: 本地业务版本已变化（期望 {expected}，实际 {current}），请重新同步/加载`。
4. **前端状态层透传与响应式同步**：
   - `createEmptyState` 保证 `businessRevision: 0`。
   - `normalizeAppState` 解析后端返回的 `businessRevision` 或 `business_revision`。

### 出处
- `apps/codex-tauri/src-tauri/src/main.rs`：`KEY_BUSINESS_REVISION`、`read_business_revision`、`save_collections_atomic_with_guard`
- `apps/pass-web/src/main.rs`：`VaultData.business_revision`、`Vault::save_with_guard`
- `apps/extension_shared/data_store.js`：`STORE_COLLECTIONS`、`LOCAL_CHANGED`
- `apps/codex-tauri/src/store.js`：`createEmptyState`、`normalizeAppState`

---

## 2. 三端存储实现差异与适配规则

### 现象 / 触发条件
- 跨端共享前端代码调用 `save_collections_atomic` 时，底层宿主实现不同：
  - Chrome 扩展：浏览器 IndexedDB 事务
  - Tauri 桌面：本地 SQLite 数据库事务
  - Pass Web：AES-GCM 加密单文件（JSON 格式加密串）持久化

### 根因
- IndexedDB 属于结构化对象仓库，版本号直接存为 `STORE_COLLECTIONS` 记录内属性。
- SQLite 采用多表或 KV 表存储，若无固定元数据表则易与业务数据混淆。
- Pass Web 每次保存写出整个加密文件，无行级锁，依赖进程内存互斥锁与文件原子重命名。

### 正确做法【已验证】
1. **SQLite 采用专用 KV 元数据键**：
   - 在 KV 表中使用 `KEY_BUSINESS_REVISION = "business_revision_v1"` 键记录字符串化整数。
   - 读取时解析为 `i64`，不存在时返回默认值 `0`。
2. **Pass Web 嵌入根结构体**：
   - 在 `VaultData` 中增加 `#[serde(default)] business_revision: i64`。
   - `save_with_guard` 在加密写出前校验并完成 `self.data.business_revision += 1`。
3. **Rust 单元测试兜底**：
   - 每端编写独立的 `local_business_revision_increments_and_guards_against_stale_expected_revision` 测试用例。
   - 验证：初始版本为 0、写操作自增为 1、旧版本保存返回含 `LOCAL_CHANGED` 错误、正确版本保存递增为 2、`app_state` 输出准确对齐。

### 出处
- `apps/codex-tauri/src-tauri/src/main.rs` 中的测试用例
- `apps/pass-web/src/main.rs` 中的测试用例
- `apps/extension_shared/tests/store.test.mjs` 中的端到端规约用例

---

## 3. 防护降级与向后兼容

### 现象 / 触发条件
- 旧版本升到新版本，历史数据库中没有 `business_revision_v1` 键，或旧快照中缺少 `business_revision` 字段。
- 历史 RPC 调用方可能未传递 `expected_revision` 参数（调用旧版接口）。

### 根因
- 存储模式向前演进时，老库数据未初始化，强制读取可能反序列化失败。
- 调用方未迁移时若直接报错会破坏现有功能。

### 正确做法【已验证】
1. **缺失时默认零值**：
   - 反序列化或读取缺失时回退为 `0`，禁止直接抛反序列化异常。
2. **可选期望版本（Option）**：
   - 基础保存函数（如 `save_collections_atomic`、`save()`）作为简易重载，默认传 `None`。
   - `expected_revision` 为 `None` 时，无条件放行并执行自增，保证老调用链路兼容。
3. **前端 store 归一化**：
   - `Number(raw?.businessRevision ?? raw?.business_revision) || 0`，同时兼容驼峰与下划线命名。

## 4. 账号编辑必须更新实际改变字段的时钟

同一账号的备注、密码等字段单独参与合并。仅更新账号整体时间，会使仍携带旧字段时间的新值丢给另一端旧值。网页端曾遗漏备注、验证码和恢复码的字段时间，以及多个字段的修改设备。

现在逐字段比较值，只有变化时才记录新的字段时间和设备，未修改字段保留原时钟。验证时让两端分别修改密码与备注、用户名及清空字段，检查两种合并顺序都保留各自修改。[双端验收记录](../docs/20261212-2055-双端同步并发与恢复验收-GPT-6.md)

## 5. 底层守卫要接到实际保存入口

【已验证】2.2.7 账号表单固定打开时的业务版本，普通创建/编辑实际传入；字段与文件夹一次保存。桌面事务内比较，网页在串行命令中比较，扩展持同源锁后重读密文再比较。

【已验证】两个页面的后一次旧版本提交被拒绝，输入保留。设置及等价回显不递增业务版本。同目录第二桌面进程由内核锁拒绝；强制终止持锁子进程后重新打开成功，锁文件存在不代表仍有持锁进程。

[整体分析](../docs/20261212-2356-项目整体分析与开发测试优先级-GPT-6.md)

## 6. 检查与提交必须共用写锁

【已验证】只在命令开头比较业务版本，不能阻止检查后、保存前插入其他写入。批量、排序、文件夹和导入也要先取得 SQLite 写锁，再读取和校验，保持到业务提交。测试使用两个真实连接和屏障争抢相同版本，只允许一个成功；单线程依次调用不能证明这一点。

【已验证】网页历史内容分条存储后，把轻量索引随主库原子提交。载荷预写允许留下未引用文件，旧载荷只能在成功提交后回收。否则“错误返回 + 内存回滚”可能掩盖磁盘变化，或删除仍被重做栈引用的文件。

【已验证】数据库事务之外的历史和恢复日志也需要同一目录的命令互斥。读请求若在业务写入中途清理“未发生修改”的日志，会破坏恢复依据；网络操作只在本地提交回调持锁，不能让慢网络占用目录命令锁。

[修复与回归](../docs/20261214-1955-Web历史原子提交与并发解锁修复-GPT-6.md)
