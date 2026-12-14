import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath, pathToFileURL } from "node:url";

const repository = fileURLToPath(new URL("../../../", import.meta.url));

test("fresh desktop/Web distribution links every UI module, including new transitive dependencies", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "pass-frontend-dist-"));
  try {
    const app = path.join(root, "apps/codex-tauri");
    fs.mkdirSync(app, { recursive: true });
    for (const entry of ["src", "scripts", "index.html", "package.json"]) {
      fs.cpSync(path.join(repository, "apps/codex-tauri", entry), path.join(app, entry), { recursive: true });
    }
    fs.mkdirSync(path.join(root, "core/pass_core"), { recursive: true });
    fs.cpSync(path.join(repository, "core/pass_core/js"), path.join(root, "core/pass_core/js"), { recursive: true });
    // QR decoding is unrelated to module resolution; use the checked-in vendor
    // file so this build regression can run without installing npm dependencies.
    const qrDir = path.join(app, "node_modules/jsqr/dist");
    fs.mkdirSync(qrDir, { recursive: true });
    fs.copyFileSync(path.join(repository, "apps/extension_chrome_web/vendor/jsQR.js"), path.join(qrDir, "jsQR.js"));
    fs.mkdirSync(path.join(app, "src/future"));
    fs.writeFileSync(path.join(app, "src/future/module.js"), 'export const value = "future";\n');
    fs.appendFileSync(path.join(app, "src/main.js"), '\nimport "./future/module.js";\n');

    execFileSync(process.execPath, [path.join(app, "scripts/prepare-dist.mjs")], { encoding: "utf8" });
    assert.equal(
      fs.readFileSync(path.join(app, "dist/src/app_version.js"), "utf8"),
      fs.readFileSync(path.join(app, "src/app_version.js"), "utf8"),
    );

    // Link the generated ESM graph without evaluating browser DOM code. This
    // detects missing imports and invalid exports, beyond a syntax-only check.
    const linkScript = `
      import fs from "node:fs";
      import vm from "node:vm";
      const modules = new Map();
      function load(url) {
        if (!modules.has(url)) modules.set(url, new vm.SourceTextModule(
          fs.readFileSync(new URL(url), "utf8"), { identifier: url }
        ));
        return modules.get(url);
      }
      const entry = load(process.argv[1]);
      await entry.link((specifier, parent) => load(new URL(specifier, parent.identifier).href));
      console.log(entry.status);
    `;
    const result = execFileSync(process.execPath, [
      "--experimental-vm-modules", "--input-type=module", "-e", linkScript,
      pathToFileURL(path.join(app, "dist/src/main.js")).href,
    ], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
    assert.equal(result.trim(), "linked");

    // 干净分发的 Chrome 管理适配器也要能链接，不能依赖工作区遗留模块。
    const extension = path.join(root, "apps/extension_chrome_web");
    assert.equal(fs.existsSync(path.join(extension, "web_login.js")), true);
    const extensionResult = execFileSync(process.execPath, [
      "--experimental-vm-modules", "--input-type=module", "-e", linkScript,
      pathToFileURL(path.join(extension, "adapter.js")).href,
    ], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
    assert.equal(extensionResult.trim(), "linked");
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
