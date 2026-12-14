#!/usr/bin/env node
// 真实后台进程验证登录、CSRF、退出、重启失效和租户隔离，全部使用临时合成账号。
import assert from "node:assert/strict";
import fs from "node:fs/promises";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const binary = path.resolve(process.argv[2]);
const root = await fs.mkdtemp(path.join(os.tmpdir(), "pass-sessions-"));
let proc;
try {
  const users = path.join(root, "users.json");
  for (const name of ["alpha", "beta"]) {
    const added = spawnSync(binary, ["--add-user", users, name], {
      input: `${name}-synthetic-login-password\n`, encoding: "utf8", windowsHide: true,
    });
    assert.equal(added.status, 0, added.stderr);
  }
  assert.equal((await fs.readFile(users, "utf8")).includes("synthetic-login-password"), false);
  const reservation = net.createServer().listen(0, "127.0.0.1");
  await once(reservation, "listening");
  const port = reservation.address().port;
  await new Promise((resolve) => reservation.close(resolve));
  const base = `http://127.0.0.1:${port}`;
  const start = async () => {
    proc = spawn(binary, [], { windowsHide: true, stdio: "ignore", env: { ...process.env,
      PASS_WEB_PORT: String(port), PASS_WEB_HOST: "127.0.0.1", PASS_WEB_DATA_DIR: root,
      PASS_WEB_USERS_FILE: users, PASS_WEB_COOKIE_SECURE: "0", PASS_WEB_REQUIRE_AUTH: "0",
      PASS_WEB_AUTH_TOKEN: "", PASS_WEB_STATIC_DIR: root } });
    for (let i = 0; i < 100; i++) {
      try { if ((await fetch(`${base}/healthz`)).ok) return; } catch {}
      assert.equal(proc.exitCode, null);
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    assert.fail("后台未启动");
  };
  const stop = async () => { const done = once(proc, "exit"); proc.kill(); await done; };
  const login = async (name) => {
    const response = await fetch(`${base}/api/login`, { method: "POST",
      headers: { "content-type": "application/json", origin: base },
      body: JSON.stringify({ username: name, password: `${name}-synthetic-login-password` }) });
    assert.equal(response.status, 200);
    const cookie = response.headers.get("set-cookie");
    assert.match(cookie, /HttpOnly; SameSite=Strict/);
    return { cookie: cookie.split(";")[0], csrf: (await response.json()).csrf };
  };
  const call = async (identity, command, args = {}, csrf = identity?.csrf) => {
    const response = await fetch(`${base}/api/invoke/${command}`, { method: "POST",
      headers: { "content-type": "application/json", origin: base, ...(identity ? { cookie: identity.cookie, "x-pass-csrf": csrf || "" } : {}) },
      body: JSON.stringify(args) });
    return { status: response.status, ...await response.json() };
  };
  await start();
  assert.equal((await call(null, "get_app_state")).status, 401);
  const alpha = await login("alpha");
  const beta = await login("beta");
  const probe = await fetch(`${base}/api/session`, { headers: { cookie: alpha.cookie, "sec-fetch-site": "cross-site" } });
  assert.equal(probe.status, 403);
  const deniedLogin = await fetch(`${base}/api/login`, { method: "POST",
    headers: { "content-type": "application/json", origin: "https://attacker.invalid" },
    body: JSON.stringify({ username: "alpha", password: "alpha-synthetic-login-password" }) });
  assert.equal(deniedLogin.status, 403);
  const missingOrigin = await fetch(`${base}/api/invoke/get_app_state`, { method: "POST",
    headers: { "content-type": "application/json", cookie: alpha.cookie, "x-pass-csrf": alpha.csrf },
    body: "{}" });
  assert.equal(missingOrigin.status, 403);
  const oversizedLogin = await fetch(`${base}/api/login`, { method: "POST",
    headers: { "content-type": "application/json", origin: base },
    body: JSON.stringify({ username: "alpha", password: "x".repeat(17 * 1024) }) });
  assert.equal(oversizedLogin.status, 413);
  assert.equal((await call(alpha, "get_app_state", {}, "wrong")).status, 401);
  const created = await call(alpha, "create_account", { input: { sites: ["alpha.invalid"], password: "only-alpha" } });
  assert.equal(created.status, 200);
  assert.equal((await call(beta, "get_app_state")).result.activeAccounts.length, 0);
  assert.equal((await call(beta, "update_account", { id: created.result.recordId, input: { sites: ["beta.invalid"] } })).status, 400);
  await call(beta, "create_folder", { name: "beta-private" });
  assert.equal((await call(alpha, "get_app_state")).result.folders.some((folder) => folder.name === "beta-private"), false);
  const logout = await fetch(`${base}/api/logout`, { method: "POST", headers: { origin: base, cookie: alpha.cookie, "x-pass-csrf": alpha.csrf } });
  assert.equal(logout.status, 200);
  assert.equal((await call(alpha, "get_app_state")).status, 401);
  assert.equal((await call(beta, "get_app_state")).status, 200);
  await stop();
  await start();
  assert.equal((await call(beta, "get_app_state")).status, 401);
  const restarted = await login("alpha");
  assert.equal((await call(restarted, "get_app_state")).result.activeAccounts[0].password, "only-alpha");
  console.log("PASS_WEB_SESSION_TENANT_ISOLATION_OK");
  await stop();
} finally {
  if (proc?.exitCode === null && proc.signalCode === null) {
    const done = once(proc, "exit"); proc.kill(); await done;
  }
  await fs.rm(root, { recursive: true, force: true });
}
