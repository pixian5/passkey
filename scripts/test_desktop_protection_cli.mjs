// 独立生成合成备份，启动实际桌面可执行文件走恢复入口，全程不打开窗口。
import assert from "node:assert/strict";
import { createCipheriv, createDecipheriv, createHash, pbkdf2Sync, randomBytes } from "node:crypto";
import { spawnSync } from "node:child_process";
import { mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";

const executable = process.argv[2];
assert.ok(executable, "需要桌面可执行文件路径");
const root = mkdtempSync(path.join(os.tmpdir(), "pass-desktop-cli-"));
const password = " synthetic master ";
const salt = randomBytes(16);
const master = pbkdf2Sync(password, salt, 310000, 32, "sha256");
const dataKey = randomBytes(32);
function seal(key, bytes, scope = "pass.tauri.vault-key-wrapper.v1") {
  const nonce = randomBytes(12);
  const cipher = createCipheriv("aes-256-gcm", key, nonce);
  cipher.setAAD(Buffer.from(scope));
  return { nonce: nonce.toString("base64"), ciphertext: Buffer.concat([cipher.update(bytes), cipher.final(), cipher.getAuthTag()]).toString("base64") };
}
function open(key, wrapped) {
  const bytes = Buffer.from(wrapped.ciphertext, "base64");
  const decipher = createDecipheriv("aes-256-gcm", key, Buffer.from(wrapped.nonce, "base64"));
  decipher.setAAD(Buffer.from("pass.tauri.vault-key-wrapper.v1"));
  decipher.setAuthTag(bytes.subarray(-16));
  return Buffer.concat([decipher.update(bytes.subarray(0, -16)), decipher.final()]);
}
const record = { enabled: true, saltB64: salt.toString("base64"),
  verifierB64: createHash("sha256").update(master).digest("base64"), iterations: 310000,
  idleLockMinutes: 5, lockPolicy: "onceUntilQuit", preferBiometrics: false, backgroundLockDelaySeconds: 60 };
const files = {
  "pass-local-vault-key-v1": seal(master, dataKey),
  "record.txt": seal(master, Buffer.from("synthetic-restore-payload")),
};
const backup = { version: 2, lock: record, files,
  integrity: seal(master, createHash("sha256").update(JSON.stringify([2, record, files])).digest()) };
const backupPath = path.join(root, "backup.json");
const destination = path.join(root, "restored");
function run(inputPassword, target = destination, source = backupPath) {
  return spawnSync(executable, ["--restore-protection-backup", source, target], {
    input: inputPassword + "\n", encoding: "utf8", windowsHide: true, timeout: 30000,
  });
}
try {
  writeFileSync(backupPath, JSON.stringify(backup));
  const wrong = run(password.trim());
  assert.equal(wrong.status, 1, wrong.stderr);
  assert.equal(existsSync(destination), false);
  const success = run(password);
  assert.equal(success.status, 0, success.stderr);
  assert.match(success.stdout, /PROTECTION_BACKUP_RESTORE_OK/);
  assert.equal(readFileSync(path.join(destination, "record.txt"), "utf8"), "synthetic-restore-payload");
  assert.equal(existsSync(path.join(destination, "pass-local-vault-key-v1")), false);
  const restored = JSON.parse(readFileSync(path.join(destination, "app_lock.json"), "utf8"));
  assert.equal(restored.enabled, true);
  assert.deepEqual(open(master, restored.wrappedVaultKey), dataKey);
  assert.equal(run(password).status, 1);
  const tampered = structuredClone(backup);
  tampered.files["renamed.txt"] = tampered.files["record.txt"];
  delete tampered.files["record.txt"];
  writeFileSync(backupPath, JSON.stringify(tampered));
  const invalidDestination = path.join(root, "tampered");
  assert.equal(run(password, invalidDestination).status, 1);
  assert.equal(existsSync(invalidDestination), false);
  console.log("PASS_DESKTOP_PROTECTION_CLI_OK");
} finally {
  master.fill(0);
  dataKey.fill(0);
  rmSync(root, { recursive: true, force: true });
}
