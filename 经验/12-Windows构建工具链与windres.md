# Windows 构建工具链与 windres

## 【已验证】

Windows GNU 构建时，`windres: preprocessing failed` 可能来自 DLL 搜索顺序，而不是资源文件或 `package.metadata`。如果 `gcc -E` 和 `cc1.exe` 也失败，先检查 PATH 中 MinGW 目录是否排在其他软件目录之前。

## 正确做法

构建前寻找同一目录中的 `gcc.exe` 与 `windres.exe`，把该目录及对应 MSYS2 `usr/bin` 放到 PATH 首位；项目脚本和 Rust 构建脚本都要处理，因为 Cargo 的不同构建依赖可能并行启动。

## 避坑

`package.metadata does not exist` 是 `tauri-winres` 对可选配置的提示。不要只添加空的 metadata 来掩盖问题，先验证 `cc1.exe --version` 和 `windres` 预处理链路。
