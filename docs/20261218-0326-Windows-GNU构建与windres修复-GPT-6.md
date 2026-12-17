# Windows GNU 构建与 windres 修复

## 现象

在 Windows GNU（GNU 工具链）环境执行 Tauri（跨平台桌面框架）构建时，`tauri-winres` 输出 `package.metadata does not exist`，随后 `windres: preprocessing failed`。继续排查发现 `gcc` 调用 `cc1` 返回 Windows 状态 `0xC0000139`，属于 DLL 入口点冲突。

## 根因

PATH 前面存在其他软件携带的 DLL 目录。MinGW 的 `gcc.exe` 找到了自己的 `cc1.exe`，但 `cc1.exe` 加载了 PATH 前面的不匹配 DLL，导致资源预处理失败。`package.metadata does not exist` 只是 `tauri-winres` 读取可选配置时的提示，不是阻断原因。

## 修复

- `apps/codex-tauri/scripts/tauri-build.mjs` 在 Windows 构建前寻找同时包含 `gcc.exe` 和 `windres.exe` 的 MinGW 目录，并将其及对应 `usr/bin` 放到子进程 PATH 首位。
- `scripts/build-desktop-windows.ps1` 增加同样的 PATH 归一化，直接执行 Windows 便携构建脚本时也使用匹配工具链。
- `apps/codex-tauri/src-tauri/build.rs` 在 Tauri 资源编译前再次固定工具链目录，覆盖直接 `cargo build` 的资源阶段。
- 修复 Tauri 新建文件夹初始化遗漏的 `field_clocks` 字段。
- 将 Tauri JavaScript 依赖升级到与 Rust Tauri `2.13.x` 对齐的 API/CLI 版本。

## 验证

- 在原始异常 PATH 下可复现 `windres: preprocessing failed`。
- 将 `C:\msys64\mingw64\bin` 置于 PATH 首位后，`windres` 资源编译通过。
- `cargo build --manifest-path apps/codex-tauri/src-tauri/Cargo.toml --locked` 通过。
- 版本已升至 `2.5.5`；线上仍是 `2.5.0`，尚未部署。

## 限制

如果环境中没有同时提供 `gcc.exe` 和 `windres.exe` 的 MinGW 工具链，Windows 构建脚本会明确报错并提示配置 `MSYS2_MINGW64_PATH`。
