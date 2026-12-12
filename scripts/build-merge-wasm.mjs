#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR
  ? path.resolve(process.env.CARGO_TARGET_DIR) : path.join(root, "core/pass_core/target");
const build = spawnSync("cargo", [
  "build", "--manifest-path", path.join(root, "core/pass_core/Cargo.toml"),
  "-p", "pass-merge-wasm", "--target", "wasm32-unknown-unknown", "--release", "--locked",
], { stdio: "inherit", env: { ...process.env, CARGO_TARGET_DIR: target } });
if (build.status !== 0) process.exit(build.status || 1);
const source = path.join(target, "wasm32-unknown-unknown/release/pass_merge_wasm.wasm");
for (const [surface, resource] of [["extension_shared", "wasm"], ["extension_chrome_web", "dist/wasm"]]) {
  const directory = path.join(root, "apps", surface, resource);
  fs.mkdirSync(directory, { recursive: true });
  fs.copyFileSync(source, path.join(directory, "pass_merge_wasm.wasm"));
}
for (const surface of ["extension_chrome_web"]) {
  fs.copyFileSync(path.join(root, "core/pass_core/js/wasm_merge_engine.js"),
    path.join(root, "apps", surface, "wasm_merge_engine.js"));
}
console.log("WASM_MERGE_BUILD_OK bytes=" + fs.statSync(source).size);
