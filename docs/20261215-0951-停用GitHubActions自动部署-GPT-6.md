# 暂停 GitHub Actions 自动部署

记录时间：2026-12-15 09:51（Asia/Taipei）。项目版本：2.3.3。

## 用户决定

用户要求 GitHub Actions（GitHub 自动化工作流）暂时停用，直到用户明确说明恢复。该要求优先于此前“代码变更后自动重新部署”的安排；此次只暂停自动化，不改动生产服务器。

## 已执行与核验

- 通过 GitHub CLI（命令行工具）检查仓库设置，并将 `pixian5/passkey` 的 Actions 设置为 `enabled=false`。复查 API 返回 `enabled=false`。
- 查询运行中和排队中的工作流，均无结果。
- `PASS_DEV_DEPLOY_ENABLED` 仓库变量仍为 `false`。
- 没有运行发布工作流，也没有连接服务器执行部署；腾讯云 Pass Web 仍运行 2.3.1，数据未被本轮操作触碰。
- 工作流配置和原生发布脚本保留在工作区，供后续审阅及隔离测试。暂停期间，推送不会执行 GitHub Actions。

## 凭据处理待办

此前聊天内容包含 GitHub Personal Access Token（个人访问令牌）和 Cloudflare 全局 API Token（应用程序接口令牌）。不要再次使用这些已暴露的令牌；应在对应控制台撤销后重新创建最小权限凭据。本文不保存令牌值。

## 恢复条件

只有用户明确要求恢复 GitHub Actions 后，才重新启用仓库设置。即使 Actions 恢复，Pass Web 部署变量也仍是 false；正式部署还须单独核验发布脚本、备份与回滚，再按用户授权操作。

[当前开发进度](20261215-0951-当前开发进度-GPT-6.md) · [下一步待实现](20261215-0951-下一步待实现-GPT-6.md)
