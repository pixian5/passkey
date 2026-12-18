# pass

跨平台密码管理器 Monorepo（单仓库多模块）。当前主管理面是 **Tauri 桌面**、**Docker Web** 和 **Chrome Web 扩展**：三端复用同一管理 UI（用户界面）和 V2 同步契约，存储及系统能力按平台适配。Rust `pass_core` 是合并权威；扩展生产环境使用同一核心编译出的 WebAssembly（网页汇编），JavaScript（脚本语言）参考实现继续参与对拍。

> 当前事实入口：[`docs/current-app-extension-implementation-reference-zh.md`](docs/current-app-extension-implementation-reference-zh.md)。逐项文档索引见 [`文档索引.md`](文档索引.md)，分类阅读导航见 [`docs/README.md`](docs/README.md)。

## 当前开发进度

版本 `2.5.5` 已完成字段级时间合并扩展，并修复 Windows GNU 构建的 `windres`（Windows 资源编译器）DLL（动态链接库）冲突。Instabox 远程验收尚未完成：当前 GitHub 登录账户仅有一台已存在的 `gh` 实例且机器名额已满；查看详情曾触发实例恢复，现已重新暂停。本机未安装 Docker，双容器验收未运行。部署前需取得明确隔离的 Ubuntu 测试实例。[最新当前开发进度](docs/20261218-1213-当前开发进度-GPT-6.md) · [最新下一步待实现](docs/20261218-1213-下一步待实现-GPT-6.md) · [Instabox 检查记录](docs/20261218-1213-Instabox测试环境检查-GPT-6.md) · [此前构建修复](docs/20261218-0326-Windows-GNU构建与windres修复-GPT-6.md) · [文档索引](文档索引.md)

此前 `2.2.4` 修复了跨平台构建与本地持久化。
1. **管理页构建完整性**：`prepare:dist` 复制完整 `src`，修复遗漏 `app_version.js` 导致桌面/Web 页面无法启动；新增干净构建的 ESM 依赖图链接回归。
2. **Windows 保存兼容**：加密 vault、应用锁、恢复日志与 SSH 主机公钥保存通过统一文件系统边界适配；Unix 保留目录 `fsync`，Windows 替换使用 write-through，避免已经落盘却返回失败。
3. **版本与验证**：Cargo.lock 读取和升版兼容 LF/CRLF；修复 Windows 合并 CLI 后缀识别，桌面 CI 扩展到 Ubuntu/Windows；补齐 Tauri 整体 payload 写入的业务版本递增。

此前里程碑回顾：**2.2.2 Web 表现层去重、删除影响计算与补偿队列调度解耦**（剥离 `dedup.js` 与 `sync_outbox_scheduler.js`，Node 单测 327 用例）；**2.1.1 Web 表现层实体排序与列表位移解耦**（扩充 `vault_filters.js`，Node 单测 254 用例）；**2.1.0 Web 表现层同步预览与差异裁决比对解耦**（剥离 `sync_preview.js`，Node 单测 249 用例）；**2.0.9 本地存储 Revision 乐观并发锁与三端 CAS 契约对齐**（Tauri SQLite、Pass Web 与扩展统一 `businessRevision` 递增与 `LOCAL_CHANGED` 守卫）；**2.0.8 Web 表现层模态弹窗与异步确认框解耦**（剥离 `dialog.js` 与 `ModalEscapeHandler`，Node 单测 240 用例）；**2.0.7 Web 表现层响应式 Store 与选择模型拆分**（剥离 `store.js` 与 `SelectionModel`，Node 单测 234 用例）；**2.0.6 Web 表现层工具集与过滤逻辑拆分**（剥离 `ui_utils.js` 与 `vault_filters.js`，Node 单测 228 用例）；**2.0.5 Web 表现层算法解耦**（剥离 `totp.js`，RFC 6238 与 Protobuf 单测闭环）；**2.0.4 Web 界面通信切面解耦与深色模式**（新建 `adapter.js` 抽象 PassClientAdapter，72 命令契约 100% 保持；引入深浅自适应变量）；**2.0.3 双端并发 CAS 混沌测试与 WebDAV ETag 防御**；**2.0.2 / 2.0.1 零警告与门禁加固**；**2.0.0 核心库 Clippy 零警告**。

网页端通过 Cloudflare Tunnel（加密隧道）提供 [pk.xbz.app](https://pk.xbz.app/) 访问。旧版本和发布前备份均已保留。历史过程见[安装记录](docs/20261213-1437-腾讯云Linux网页端安装与后台验收-GPT-6.md)、[域名验收](docs/20261215-0316-腾讯云手动升级与域名验收-GPT-6.md)和[回滚修复](docs/20261215-1040-Linux旧版目录回滚修复-GPT-6.md)。

## 下一步待实现

下一步在隔离 Ubuntu 实例构建并部署 2.5.5，完成字段交错编辑、账号删除恢复、旧数据导入迁移及服务健康/回滚验收；双容器脚本仅能证明双客户端行为，真实双设备验收还需两个独立设备或 VM。[最新下一步待实现](docs/20261218-1213-下一步待实现-GPT-6.md)

2.2.8 补齐 Chrome（浏览器）新版管理桥与后台统一锁，工作区及敏感设置使用后台主密码保护的数据密钥，迁移先保留加密恢复点并删除旧裸密钥；本地 340 项测试与真实浏览器复制存储后主密码解锁验收通过。[修复记录](docs/20261213-1100-Chrome统一锁与工作区密钥迁移-GPT-6.md)

安装目录、访问与维护命令见[服务器安装验收](docs/20261213-1437-腾讯云Linux网页端安装与后台验收-GPT-6.md)；后续安排见[下一步计划](docs/20261213-1437-下一步待实现-GPT-6.md)。此前[综合验收](docs/20261213-0410-故障恢复性能与开发部署验收-GPT-6.md)保留为开发记录。

## 当前入口

| 入口 | 路径 | 当前角色 | 主要限制 |
| --- | --- | --- | --- |
| Tauri 桌面 | [`apps/codex-tauri`](apps/codex-tauri/README.md) | Windows / macOS / Linux 统一桌面壳，主力管理 UI | Touch ID（指纹识别）仅 macOS；同一目录限制一个写实例 |
| Docker Web | [`apps/pass-web`](apps/pass-web/README.md) | 无 GUI / Ubuntu / Docker 浏览器管理面 | 配置网页登录后按用户 UUID 隔离保险库；未配置时为单保险库；同一目录只允许一个写实例 |
| Chrome Web 扩展 | [`apps/extension_chrome_web`](apps/extension_chrome_web/README.md) | 正式 Chrome MV3 扩展，含管理页、自动填充、WebAuthn 和后台同步 | 不提供系统指纹解锁；SSH 创建服务只保存草稿 |
| 扩展共享层 | [`apps/extension_shared`](apps/extension_shared/README.md) | popup、content script、background、WebAuthn、Firefox/Safari 共享源码 | 改源码后必须重新构建并刷新平台壳层 |
| Rust Core | [`core/pass_core`](core/pass_core/README.md) | V2 合并、领域类型、CSV、同步契约与 FFI | `pass-storage` 仍是候选规范化 DDL，主端未执行 |
| 自建同步服务 | [`apps/sync_server_ubuntu`](apps/sync_server_ubuntu/README.md) | Ubuntu Python 同步服务，提供 V2 state/version/audit/restore API | 服务端只存快照和版本，不做业务合并 |
| macOS 平台模块 | [`apps/app_macos`](apps/app_macos/README.md) | AutoFill、Credential Exchange、旧 SwiftUI 与迁移参考 | 不再作为跨桌面主端 |
| Firefox / Safari 壳 | [`apps/extension_firefox`](apps/extension_firefox/README.md)、[`apps/extension_safari`](apps/extension_safari/README.md) | 基于共享扩展代码的浏览器壳层 | 未纳入三端命令矩阵，不能宣称与 Chrome 管理能力等价 |
| Android Provider（凭据提供者） | [`apps/android_credential_provider`](apps/android_credential_provider/README.md) | Android 14+ 主密码保险库、Credential Manager 密码/通行密钥路径、域关联校验和可选定期同步 | 真实系统交互、RP（依赖方）兼容与设备同步尚未实测；Credential Exchange（凭据交换）未实现 |

## 目录结构

```text
pass/
├── core/pass_core/                # Rust workspace：domain / merge / csvio / transport / storage / ffi / wasm
├── apps/codex-tauri/              # Tauri 2 桌面主端
├── apps/pass-web/                 # Docker / Ubuntu Web 端
├── apps/extension_chrome_web/     # 正式 Chrome 扩展壳层与生成产物
├── apps/extension_shared/         # 扩展共享源码与构建脚本
├── apps/extension_firefox/        # Firefox 壳层
├── apps/extension_safari/         # Safari Web Extension + host app
├── apps/app_macos/                # macOS 系统能力和旧 SwiftUI 参考
├── apps/android_credential_provider/
├── apps/sync_server_ubuntu/       # 生产自建同步服务
├── apps/sync_server_local/        # macOS 本地开发启动脚本
├── docs/                          # 当前事实、契约、历史设计和审计记录
└── scripts/                       # 版本、构建、测试、审计和同步脚本
```

## 版本与构建

仓库根目录 [`VERSION`](VERSION) 是唯一版本来源。每轮完成修改后执行：

```bash
node scripts/version.mjs bump
node scripts/version.mjs check
```

`scripts/version.mjs check` 会检查包清单、Cargo、Xcode、Android、扩展 manifest、文档当前版本和内嵌同步服务器副本。版本号按 base-10 进位：`1.6.9 -> 1.7.0`。

共享 UI 与扩展构建关系：

- Tauri/Docker Web/Chrome 管理页源码在 `apps/codex-tauri/src`；`npm run prepare:dist` 生成 Tauri/Docker Web 资源并同步 Chrome 管理页文件。
- 扩展 popup/content/background/WebAuthn 源码在 `apps/extension_shared`；`npm run build` 生成共享 `dist/`。
- Chrome 正式扩展加载 `apps/extension_chrome_web`；运行 `./scripts/build-extension-chrome-web.sh` 将共享扩展 bundle、图标和管理页刷新到该目录。

## 本地验证

首选根级检查：

```bash
bash scripts/test_all.sh
```

默认检查版本、扩展 JS、Python 单测、Rust workspace、命令矩阵和 Markdown 链接。Docker 与 Android 套件需要显式开启：

```bash
bash scripts/test_all.sh --docker
bash scripts/test_all.sh --android
```

常用分模块命令：

```bash
node scripts/version.mjs check
cd apps/extension_shared && npm test && npm run build
./scripts/build-extension-chrome-web.sh

TASK_CARGO_TARGET_DIR="$(mktemp -d)"
cd core/pass_core
CARGO_TARGET_DIR="$TASK_CARGO_TARGET_DIR" cargo test --workspace --locked
CARGO_TARGET_DIR="$TASK_CARGO_TARGET_DIR" cargo build -p pass-merge --bin pass-merge-cli --locked
CARGO_TARGET_DIR="$TASK_CARGO_TARGET_DIR" node js/check_merge_parity.mjs
```

按实际宿主选择工具链；Ubuntu 部署、systemd 与 POSIX 权限测试需要对应环境，不能把 Windows 的路径或权限语义当成 Unix。Python 优先项目内 `.venv`。

## 文档地图

| 目的 | 文档 |
| --- | --- |
| 当前事实和能力边界 | [`docs/current-app-extension-implementation-reference-zh.md`](docs/current-app-extension-implementation-reference-zh.md) |
| 文档索引和阅读规则 | [`docs/README.md`](docs/README.md) |
| 架构边界 | [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)、[`docs/cross-platform-architecture-zh.md`](docs/cross-platform-architecture-zh.md) |
| 三端命令、数据和同步契约 | [`docs/three-surface-unification-zh.md`](docs/three-surface-unification-zh.md)、[`docs/three-surface-command-matrix-zh.md`](docs/three-surface-command-matrix-zh.md)、[`docs/sync-protocol-v2.md`](docs/sync-protocol-v2.md) |
| 扩展网页内浮窗 | [`docs/browser-extension-in-page-prompts-zh.md`](docs/browser-extension-in-page-prompts-zh.md) |
| Web/Docker 运行和发布 | [`docs/pass-web-docker-development-zh.md`](docs/pass-web-docker-development-zh.md)、[`apps/pass-web/README.md`](apps/pass-web/README.md) |
| 历史设计和路线图 | [`docs/password-manager-design-zh.md`](docs/password-manager-design-zh.md)、[`docs/dev-roadmap-a-c-j-g-zh.md`](docs/dev-roadmap-a-c-j-g-zh.md)、[`docs/implementation-spec-full-zh.md`](docs/implementation-spec-full-zh.md) |

历史/蓝图文档保留用于追溯，不可反向推导为当前能力。改功能前先读“当前事实 → 契约 → 专题文档 → 历史材料”。

## 不要误解的边界

- Chrome WebDAV 已接入后台统一调度；不要再把 Chrome 写成未接入 WebDAV。
- Firefox、Safari、Android 和旧 SwiftUI 不是三端管理面等价实现。
- Chrome 内容脚本的账号选择和保存/更新确认浮窗使用 closed Shadow DOM + manual Popover，支持拖动；保存/更新确认不会自动消失。
- Docker Web 配置 `PASS_WEB_USERS_FILE` 和 `PASS_WEB_REQUIRE_AUTH=1` 后提供网页登录与多租户保险库隔离；不配置网页登录时仍是单保险库模式，同一数据目录仅允许一个写实例。
- WebDAV 只有 ETag/If-Match，没有自建服务器的版本列表、审计和恢复接口。
- 软件 Passkey 私钥可同步，不等价于硬件认证器不可导出的安全属性。

## 贡献与提交

本项目按 `$pixian-dev-workflow` 收尾：验证成功、版本 +0.0.1、更新 `.gitignore` / 文档、中文 commit、推送到 `pixian5/passkey`。不要提交私密凭据、SSH key、`.env`、本地数据库、浏览器测试 profile 或构建缓存。
