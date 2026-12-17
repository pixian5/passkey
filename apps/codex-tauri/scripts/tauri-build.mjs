import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";

// 判断目录中是否同时存在 GNU Windows 构建需要的工具。
function hasMinGWTools(directory) {
  return ["gcc.exe", "windres.exe"].every((name) =>
    fs.existsSync(path.join(directory, name)),
  );
}

// Windows 环境变量键名可能保留为 path 或 PATH，读取时必须忽略大小写。
function findPathKey(environment) {
  return Object.keys(environment).find((key) => key.toLowerCase() === "path");
}

// 从当前 PATH 和常见 MSYS2（Windows Unix 工具链）目录中寻找完整工具链。
function findMinGWDirectory(currentPath) {
  const pathEntries = (currentPath ?? "")
    .split(path.delimiter)
    .filter(Boolean);
  const candidates = [
    ...pathEntries,
    process.env.MSYS2_MINGW64_PATH,
    process.env.MINGW64_BIN,
    "C:\\msys64\\mingw64\\bin",
    "C:\\msys64\\ucrt64\\bin",
    "C:\\msys64\\clang64\\bin",
    "C:\\mingw64\\bin",
  ].filter(Boolean);

  const seen = new Set();
  for (const candidate of candidates) {
    const directory = path.resolve(candidate);
    if (seen.has(directory)) continue;
    seen.add(directory);
    if (hasMinGWTools(directory)) return directory;
  }
  return null;
}

const environment = { ...process.env };
if (process.platform === "win32") {
  const pathKey = findPathKey(environment) ?? "PATH";
  const minGWDirectory = findMinGWDirectory(environment[pathKey]);
  if (!minGWDirectory) {
    console.error(
      "未找到同时包含 gcc.exe 和 windres.exe 的 MinGW 工具链，请先安装 MSYS2 MinGW 或配置 MSYS2_MINGW64_PATH。",
    );
    process.exit(1);
  }

  // 把工具链放到 PATH 首位，避免其它软件携带的 DLL 覆盖 MSYS2 的依赖。
  const pathEntries = (environment[pathKey] ?? "")
    .split(path.delimiter)
    .filter((entry) => path.resolve(entry) !== minGWDirectory);
  const msysRoot = path.resolve(minGWDirectory, "..", "..");
  const msysUsrBin = path.join(msysRoot, "usr", "bin");
  const prefix = [minGWDirectory];
  if (fs.existsSync(msysUsrBin)) prefix.push(msysUsrBin);
  const normalizedPath = [...prefix, ...pathEntries].join(path.delimiter);
  // Windows 环境变量名不区分大小写，但 Node 可能保留原始键名；只保留原键名避免子进程取到旧 PATH。
  for (const key of Object.keys(environment)) {
    if (key.toLowerCase() === "path" && key !== pathKey) delete environment[key];
  }
  environment[pathKey] = normalizedPath;
  console.log(`Windows GNU 构建使用 MinGW 工具链：${minGWDirectory}`);
}

const localCli = path.resolve("node_modules", "@tauri-apps", "cli", "tauri.js");
const command = fs.existsSync(localCli)
  ? process.execPath
  : process.platform === "win32"
    ? "tauri.cmd"
    : "tauri";
const args = fs.existsSync(localCli) ? [localCli, "build"] : ["build"];
const result = spawnSync(command, args, {
  env: environment,
  stdio: "inherit",
});

if (result.error) {
  console.error(`启动 Tauri 构建失败：${result.error.message}`);
  process.exit(1);
}
process.exit(result.status ?? 1);
