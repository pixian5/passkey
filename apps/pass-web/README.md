# Pass Web（Ubuntu / Docker 无 GUI 版）

这是 Pass 的无 GUI 网页版当前实现，复用 Tauri 生成的统一管理 UI。完整三阶段方案见 [`docs/pass-web-three-stage-design-zh.md`](../../docs/pass-web-three-stage-design-zh.md)，Docker 专项开发、发布和运维规范见 [`docs/pass-web-docker-development-zh.md`](../../docs/pass-web-docker-development-zh.md)。它复用 `pass_merge::v2` 的账号、文件夹和同步数据结构，并直接提供与 Tauri 前端兼容的命令 RPC：

- 账号新建、编辑、回收站、恢复、永久删除
- 文件夹创建、删除、账号归属和排序
- 置顶、撤销、重做、历史列表
- TOTP/同步设置的基础数据保存
- AES-256-GCM 加密的数据文件和独立密钥文件

Pass Web 支持两种模式：未配置 `PASS_WEB_USERS_FILE` 时为单保险库；配置用户文件并设 `PASS_WEB_REQUIRE_AUTH=1` 后启用网页登录、安全 Cookie 和按用户 UUID 隔离的独立保险库。账户通过 `pass-web --add-user <用户文件> <用户名>` 创建，密码从标准输入读取，最多 256 个账户。公网模式应启用 Secure Cookie 并通过 HTTPS 反向代理；`PASS_WEB_AUTH_TOKEN` 是旧式网页访问令牌，不等同于同步 Bearer Token。Docker 默认只发布宿主机回环端口，并用 `PASS_WEB_TRUSTED_LOOPBACK_PROXY=1` 支持本机开发；对外服务应关闭该开关并配置网页登录。启动时通过内核文件锁拒绝同一数据目录的第二个写实例，目前没有跨进程 revision/CAS。进程退出或崩溃时内核自动释放锁，遗留普通文件不需要人工删除。

## 网页静态资源缓存

服务返回首页时，为脚本和样式加上 `/assets/<版本号>/` 前缀。模块使用相对路径导入其他文件，浏览器会保留这个前缀。首页和无版本地址返回 `no-store`（禁止存储），带版本的静态文件可以缓存一年。缺失的资源和不匹配的版本返回 404，避免把首页或其他版本的内容缓存为脚本。

每次修改静态资源都要递增版本并重新构建网页和服务。发布后从首页提取真实入口，沿相对导入检查版本文件，再与 `/healthz` 核对。已打开的标签页需刷新才能加载新版本。

## 查询程序版本

从 2.3.8 起，运行 `pass-web --version` 或 `pass-web -V` 只打印程序名和编译版本后退出。查询不加载服务配置、不创建数据目录、不监听端口。无参数时才启动网页服务。未知参数或参数数量不正确会显示用法并以非零状态退出。

旧程序可能忽略版本参数并启动服务。无法确认程序版本时，请先查看发布目录的 `VERSION` 文件或运行中服务的 `/healthz` 接口。

## 本机运行

```bash
cd apps/codex-tauri
npm install
npm run prepare:dist
cd apps/pass-web
cargo run
```

默认监听 `127.0.0.1:53335`，静态页面默认从 `../codex-tauri/dist` 读取。测试浏览器访问：<http://127.0.0.1:53335/>。

常用环境变量：

```text
PASS_WEB_HOST=127.0.0.1
PASS_WEB_PORT=53335
PASS_WEB_DATA_DIR=./data
PASS_WEB_STATIC_DIR=../codex-tauri/dist
PASS_WEB_AUTH_TOKEN=（单保险库的旧式访问令牌；网页登录模式不需要）
PASS_WEB_USERS_FILE=（可选；设置后使用独立用户会话和租户保险库）
PASS_WEB_REQUIRE_AUTH=1（公网部署必须启用）
PASS_WEB_COOKIE_SECURE=1（HTTPS 站点的会话 Cookie 必须启用）
PASS_WEB_TRUSTED_LOOPBACK_PROXY=0
PASS_WEB_MAX_BODY_BYTES=33554432
PASS_WEB_ALLOWED_HOSTS=（可信反向代理使用的主机名，逗号分隔）
PASS_WEB_ALLOWED_ORIGINS=（允许调用 API 的完整来源，逗号分隔）
```

网页默认检查 Host（主机）与 Origin（来源）、拒绝跨站 API（应用接口）请求，并给页面和接口加安全响应头。主密码错误会触发最长 60 秒的指数退避；解锁计算返回时检查状态代次，避免覆盖期间的改密、锁定或保存。显式允许来源不会代替网页登录或网页访问令牌认证。

2.4.2 开始，`history/` 每组最多含一个完整恢复点和 19 份加密增量。索引随主库原子提交。`PASS_WEB_HISTORY_MAX_BYTES` 设置历史总字节预算，默认 268,435,456，至少保留最近一次恢复状态。旧独立索引或内嵌载荷迁移前创建 `history-migration-backup-*` 备份。第 1 版主库内索引首次写入增量后升至第 2 版，升级前应停服并另存完整目录。回退前保全新写入，再恢复对应旧程序和备份。[恢复验收](../../docs/20261215-1817-增量历史存储与恢复验收-GPT-6.md)

## Docker

```bash
cd apps/pass-web
docker compose up -d --build
```

默认只绑定宿主机 `127.0.0.1:53335`，Compose 以 `PASS_WEB_TRUSTED_LOOPBACK_PROXY=1` 声明这一前提，因此回环本机开发可不设置访问令牌。公网部署应在外部配置中指定 `PASS_WEB_USERS_FILE`、`PASS_WEB_REQUIRE_AUTH=1`、`PASS_WEB_COOKIE_SECURE=1`，将 `PASS_WEB_TRUSTED_LOOPBACK_PROXY` 设为 `0`，并通过 Caddy/Nginx 提供 HTTPS。用户文件应限制为仅服务账户可读；程序不会自动创建首个用户。

容器数据在 Docker volume `pass_web_data` 中。未启用应用锁时保留 `pass-web-vault-v1.enc` 和 `pass-web-vault-key-v1`；启用后必须保留 `pass-web-vault-v1.enc` 和 `pass-web-vault-key-wrapper-v1.json`。后者由主密码派生密钥包装 vault key，重启后必须解锁；丢失相应密钥材料将无法解密保险库。

生产环境建议用 Caddy/Nginx 反向代理 HTTPS，只开放 443，不要把 53335 直接暴露到公网；同时定期备份 `/data`。

## Web 端当前功能边界

已可用：

- 用户配置启用时，保险库数据按用户 UUID 隔离；未启用时为单保险库。账号、文件夹、回收站、批量恢复、撤销、重做和历史记录均可用。
- 加密 vault、主密码锁、同步设置与 WebDAV 偏好自动保存、同步密钥生成。
- 自建服务器和 WebDAV 的预览、合并、云端覆盖、本地覆盖、ETag/If-Match、冲突后重新拉取并合并重试。
- 同步包浏览器下载；导入前差异预览和确认；加密同步包解密、安全检查和字段级合并。
- CSV 导入导出、Google Authenticator 导入、文件夹网站规则、文件夹去重、演示数据。
- 本地安全快照、服务器版本读取和恢复、端点健康检测、SSH/创建服务草稿与凭据加密保存。
- 自建服务器返回 `X-Sync-Max-Body-Bytes` 时，Pass Web 会在上传前核对序列化请求大小；超限任务保留本地数据并暂停自动重试。未返回该响应头时按 8 MiB 协议默认值预检。
- Docker 健康检查和浏览器 `fetch` RPC 适配。
- 安全 Cookie 会话、来源/CSRF 校验、登录速率和请求体上限；用户管理目前使用受保护的配置文件和命令行。

确实属于桌面专属或需要 Web 等价方案：

- macOS Touch ID、系统托盘、窗口菜单和原生窗口状态。
- 系统 AutoFill/Credential Provider 和 macOS 钥匙串直接集成。
- 原生文件选择器；Web 版应使用浏览器上传、下载或 File System Access API。
- 直接通过网页执行 SSH 部署。该功能会让公开的 Web 服务具备远程命令执行能力，因此 Web 版只保存草稿、检测端点；实际部署请使用桌面版或服务器端 Docker/systemd。

## 验证

```bash
cargo test --locked
node ../../scripts/test_pass_web_faults.mjs target/debug/pass-web
cd /Users/x/code/pass
bash scripts/test_all.sh
# 生命周期/重启验证需要 Docker daemon：
bash scripts/test_all.sh --docker
```

当前事实和安全边界见 [`../../docs/current-app-extension-implementation-reference-zh.md`](../../docs/current-app-extension-implementation-reference-zh.md)。

Ubuntu（发行版）可参考 pass-web.service.example，Caddy（反向代理）可参考 Caddyfile.example。截至 2026 年 12 月 20 日，腾讯云运行原生 systemd 服务：主分支推送先由 pass-web-container.yml 执行隔离容器生命周期回归，再调用 deploy-development.yml 构建并部署到 $HOME/passkey-web；部署由 PASS_DEV_DEPLOY_ENABLED 控制，使用停服备份、健康检查和失败回滚。deploy-pass-web.yml 是目标为 /opt/pass 的旧 Docker 手动发布流程，不是当前生产发布入口。当前 2.5.6 已通过 Pass Web Container 工作流并由自动部署发布，公网 /healthz 返回 2.5.6；实施细节见[Instabox 双客户端验收记录](../../docs/20261219-2123-Instabox双客户端字段合并与旧包迁移验收-GPT-6.md)和[查漏补缺复核](../../docs/20261220-0057-查漏补缺复核-GPT-6.md)；自动部署配置见[部署记录](../../docs/20261216-0010-恢复原生服务自动部署-GPT-6.md)，安装目录和维护命令见[安装记录](../../docs/20261213-1437-腾讯云Linux网页端安装与后台验收-GPT-6.md)。

## 后续阶段

- 生产级多用户隔离、网页登录会话、WebAuthn、审计日志和权限管理。
- 跨进程文件锁/revision/CAS；完成前保持每个数据目录只有一个 Web 写进程。
- 独立的管理员部署 API 需要额外的网络隔离、权限模型和审计，不能复用普通保险库网页接口。
- macOS Touch ID、系统托盘、窗口尺寸和原生文件选择器属于桌面专属能力，网页端会改用浏览器会话、上传和下载。
