import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";
import { IDBKeyRange, indexedDB } from "fake-indexeddb";

globalThis.indexedDB = indexedDB;
globalThis.IDBKeyRange = IDBKeyRange;

function createStorageArea() {
  const values = new Map();
  return {
    async get(keys) {
      const result = {};
      const requested = Array.isArray(keys) ? keys : [keys];
      for (const key of requested) {
        if (values.has(key)) result[key] = values.get(key);
      }
      return result;
    },
    async set(entries) {
      for (const [key, value] of Object.entries(entries)) values.set(key, value);
    },
    async remove(keys) {
      for (const key of Array.isArray(keys) ? keys : [keys]) values.delete(key);
    },
    async clear() {
      values.clear();
    },
  };
}

const local = createStorageArea();
const session = createStorageArea();
globalThis.chrome = { storage: { local, session } };

const {
  disableDataEncryption,
  getAccounts,
  getAllData,
  getAllDataSnapshot,
  getFolders,
  getPasskeys,
  getSafetySnapshots,
  getSyncOutbox,
  getSyncSecrets,
  lockDataEncryption,
  migrateLegacySyncSecrets,
  resetDataStoreRuntimeForTests,
  rewrapDataEncryption,
  setSyncSecrets,
  setSafetySnapshots,
  setAllData,
  setAccounts,
  setSyncOutbox,
  sanitizeHistoryAction,
  unlockDataEncryption,
  migrateWorkspaceProtection,
  readWorkspaceValue,
  writeWorkspaceValue,
  enableDataProtection,
} = await import("../data_store.js");
const {
  base64ToBytes,
  bytesToBase64,
  createLockMasterCredential,
} = await import("../lock_crypto.js");

const WRAPPED_KEY = "pass.data.wrappedEncryptionKey.v2";
const LEGACY_KEY = "pass.data.encryptionKey.v1";
const SESSION_KEY = "pass.data.sessionEncryptionKey.v2";
const WEBDAV_PASSWORD_KEY = "pass.sync.webdav.password.v2";
const SERVER_TOKEN_KEY = "pass.sync.server.token.v2";
const SYNC_ENCRYPTION_KEY = "pass.sync.encryptionKey.v1";
const LEGACY_SNAPSHOTS_KEY = "pass.localSafetySnapshots.v1";
const V2_AAD = new TextEncoder().encode("pass.data.encryptionKey.v2");
const V3_AAD = new TextEncoder().encode("pass.data.encryptionKey.v3");
const V4_AAD = new TextEncoder().encode("pass.data.encryptionKey.v4");

async function createV2Envelope(password, credential, rawKey) {
  const material = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(password.trim()),
    "PBKDF2",
    false,
    ["deriveKey"]
  );
  const wrappingKey = await crypto.subtle.deriveKey(
    {
      name: "PBKDF2",
      hash: "SHA-256",
      salt: base64ToBytes(credential.saltBase64),
      iterations: credential.iterations,
    },
    material,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt"]
  );
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const ciphertext = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv: nonce, additionalData: V2_AAD },
    wrappingKey,
    rawKey
  );
  return {
    version: 2,
    nonceBase64: bytesToBase64(nonce),
    ciphertextBase64: bytesToBase64(new Uint8Array(ciphertext)),
  };
}

async function createV3Envelope(password, rawKey) {
  const salt = crypto.getRandomValues(new Uint8Array(16));
  const material = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(password.trim()),
    "PBKDF2",
    false,
    ["deriveKey"]
  );
  const wrappingKey = await crypto.subtle.deriveKey(
    { name: "PBKDF2", hash: "SHA-256", salt, iterations: 310000 },
    material,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt"]
  );
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const ciphertext = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv: nonce, additionalData: V3_AAD },
    wrappingKey,
    rawKey
  );
  return {
    version: 3,
    kdf: "PBKDF2-SHA-256",
    iterations: 310000,
    wrapSaltBase64: bytesToBase64(salt),
    nonceBase64: bytesToBase64(nonce),
    ciphertextBase64: bytesToBase64(new Uint8Array(ciphertext)),
  };
}

async function readEncryptedCollectionRow(key) {
  const database = await new Promise((resolve, reject) => {
    const request = indexedDB.open("pass.local.db.v1", 1);
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
  try {
    return await new Promise((resolve, reject) => {
      const request = database
        .transaction("collections", "readonly")
        .objectStore("collections")
        .get(key);
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });
  } finally {
    database.close();
  }
}

beforeEach(async () => {
  await lockDataEncryption();
  await local.clear();
  await session.clear();
  await resetDataStoreRuntimeForTests();
  await new Promise((resolve, reject) => {
    const request = indexedDB.deleteDatabase("pass.local.db.v1");
    request.onsuccess = () => resolve();
    request.onerror = () => reject(request.error || new Error("failed to reset indexeddb"));
    request.onblocked = () => resolve();
  });
  await resetDataStoreRuntimeForTests();
});

test("操作历史不会保留密码、TOTP、恢复码或备注内容", () => {
  assert.equal(sanitizeHistoryAction("example.com：密码改为secret-value"), "example.com：密码已修改");
  assert.equal(sanitizeHistoryAction("example.com: password changed to secret-value"), "example.com：密码已修改");
  assert.equal(sanitizeHistoryAction("example.com：TOTP 改为JBSWY3DPEHPK3PXP"), "example.com：TOTP 已修改");
  assert.equal(sanitizeHistoryAction("example.com: totp changed to JBSWY3DPEHPK3PXP"), "example.com：TOTP 已修改");
  assert.equal(sanitizeHistoryAction("example.com：恢复码改为123456"), "example.com：恢复码已修改");
  assert.equal(sanitizeHistoryAction("example.com: recovery codes changed to 123456"), "example.com：恢复码已修改");
  assert.equal(sanitizeHistoryAction("example.com：备注改为private note"), "example.com：备注已修改");
  assert.equal(sanitizeHistoryAction("example.com: note changed to private note"), "example.com：备注已修改");
  assert.equal(sanitizeHistoryAction("account：创建账号（用户名改为alice，密码改为secret-value）"), "新建账号");
  assert.equal(sanitizeHistoryAction("account: created account (username changed to alice, password changed to secret-value)"), "新建账号");
});

test("v4 包装不能被主密码摘要直接解密，且锁定会清除会话密钥", async () => {
  const password = "correct horse battery staple";
  const credential = await createLockMasterCredential(password);
  const rawKey = crypto.getRandomValues(new Uint8Array(32));
  await local.set({ [LEGACY_KEY]: bytesToBase64(rawKey) });

  await unlockDataEncryption(password, credential);

  const stored = await local.get([WRAPPED_KEY, LEGACY_KEY]);
  const wrapped = stored[WRAPPED_KEY];
  assert.equal(wrapped.version, 4);
  assert.equal(wrapped.kdf, "PBKDF2-SHA-256");
  assert.notEqual(wrapped.wrapSaltBase64, credential.saltBase64);
  assert.equal(stored[LEGACY_KEY], undefined);

  const leakedDigestKey = await crypto.subtle.importKey(
    "raw",
    base64ToBytes(credential.digestBase64),
    "AES-GCM",
    false,
    ["decrypt"]
  );
  await assert.rejects(() => crypto.subtle.decrypt(
    {
      name: "AES-GCM",
      iv: base64ToBytes(wrapped.nonceBase64),
      additionalData: V4_AAD,
    },
    leakedDigestKey,
    base64ToBytes(wrapped.ciphertextBase64)
  ));

  await lockDataEncryption();
  assert.equal((await session.get([SESSION_KEY]))[SESSION_KEY], undefined);
  await assert.rejects(() => unlockDataEncryption("wrong password", credential));
  await unlockDataEncryption(password, credential);
  assert.deepEqual(
    base64ToBytes((await session.get([SESSION_KEY]))[SESSION_KEY]),
    rawKey
  );
});

test("并行首次写入所有集合使用同一个数据密钥", async () => {
  await setAllData({
    accounts: [{ accountId: "account-1", sites: ["microsoftonline.com"], username: "alice", password: "" }],
    folders: [{ id: "folder-1", name: "工作" }],
    passkeys: [{ credentialIdB64u: "credential-1", rpId: "microsoftonline.com" }],
  });

  assert.equal((await getAccounts()).length, 1);
  assert.equal((await getFolders()).length, 1);
  assert.equal((await getPasskeys()).length, 1);
});

test("完整写入会在同一快照中保存全局与文件夹顺序", async () => {
  await setAllData({
    accounts: [{ accountId: "account-1", sites: ["example.com"], username: "", password: "" }],
    folders: [{ id: "folder-1", name: "工作" }],
    passkeys: [],
    allRegularAccountIds: ["account-1"],
    allRegularOrderUpdatedAtMs: 10,
    allRegularOrderUpdatedDeviceName: "Mac",
    folderOrderIds: ["folder-1"],
    folderOrderUpdatedAtMs: 11,
    folderOrderUpdatedDeviceName: "Mac",
    deviceName: "Mac",
  });
  const data = await getAllData();
  assert.deepEqual(data.allRegularAccountIds, ["account-1"]);
  assert.deepEqual(data.folderOrderIds, ["folder-1"]);
  assert.equal(data.allRegularOrderUpdatedAtMs, 10);
  assert.equal(data.folderOrderUpdatedAtMs, 11);
});

test("同步旧快照不能覆盖期间保存的账号或排序", async () => {
  await setAllData({ accounts: [{ accountId: "a", note: "初始" }], folders: [], passkeys: [] });
  const initial = await getAllDataSnapshot();
  await setAccounts([{ accountId: "a", note: "用户刚编辑" }]);
  await assert.rejects(
    setAllData(initial.payload, { expectedRevision: initial.revision }),
    { code: "LOCAL_CHANGED" },
  );
  const edited = await getAllDataSnapshot();
  assert.equal(edited.payload.accounts[0].note, "用户刚编辑");
  await setAllData({ ...edited.payload, allRegularAccountIds: ["b", "a"], allRegularOrderUpdatedAtMs: 100 });
  await assert.rejects(
    setAllData(edited.payload, { expectedRevision: edited.revision }),
    { code: "LOCAL_CHANGED" },
  );
  assert.deepEqual((await getAllData()).allRegularAccountIds, ["b", "a"]);
});

test("同一业务版本的两个并发提交只允许一个成功", async () => {
  const initial = await getAllDataSnapshot();
  const results = await Promise.allSettled(["甲", "乙"].map((note) => setAllData({
    ...initial.payload,
    accounts: [{ accountId: note }],
    folders: [{ id: note }],
    allRegularAccountIds: [note],
  }, { expectedRevision: initial.revision })));
  assert.equal(results.filter((item) => item.status === "fulfilled").length, 1);
  const rejected = results.find((item) => item.status === "rejected");
  assert.equal(rejected.reason.code, "LOCAL_CHANGED");
  const saved = await getAllDataSnapshot();
  assert.equal(saved.revision, initial.revision + 1);
  assert.equal(saved.payload.accounts[0].accountId, saved.payload.folders[0].id);
  assert.equal(saved.payload.accounts[0].accountId, saved.payload.allRegularAccountIds[0]);
});

test("辅助队列和安全快照写入不会使业务比较交换失效", async () => {
  const initial = await getAllDataSnapshot();
  await setSyncOutbox([]);
  await setSafetySnapshots([]);
  await setSyncSecrets({ encryptionKey: "" });
  assert.equal((await getAllDataSnapshot()).revision, initial.revision);
  const revision = await setAllData({ ...initial.payload, accounts: [{ accountId: "a" }] }, {
    expectedRevision: initial.revision,
  });
  assert.equal(revision, initial.revision + 1);
});

test("读取快照与全量写入并发时不会拼接不同版本的集合", async () => {
  const payload = (id) => ({ accounts: [{ accountId: id }], folders: [{ id }], passkeys: [], allRegularAccountIds: [id] });
  await setAllData(payload("初始"));
  const reads = await Promise.all(Array.from({ length: 12 }, async (_, index) => {
    await setAllData(payload(String(index)));
    return getAllDataSnapshot();
  }));
  for (const { payload: snapshot } of reads) {
    assert.equal(snapshot.accounts[0].accountId, snapshot.folders[0].id);
    assert.equal(snapshot.accounts[0].accountId, snapshot.allRegularAccountIds[0]);
  }
});

test("正确主密码解开 v2 后会立即迁移并重包为 v4", async () => {
  const password = "migration password";
  const credential = await createLockMasterCredential(password);
  const rawKey = crypto.getRandomValues(new Uint8Array(32));
  const v2Envelope = await createV2Envelope(password, credential, rawKey);
  await local.set({ [WRAPPED_KEY]: v2Envelope });

  await unlockDataEncryption(password, credential);

  const migrated = (await local.get([WRAPPED_KEY]))[WRAPPED_KEY];
  assert.equal(migrated.version, 4);
  assert.equal(migrated.kdf, "PBKDF2-SHA-256");
  assert.notEqual(migrated.wrapSaltBase64, credential.saltBase64);
  assert.deepEqual(
    base64ToBytes((await session.get([SESSION_KEY]))[SESSION_KEY]),
    rawKey
  );
});

test("带首尾空格的主密码保持原样，旧 v3 包装会迁移到 v4", async () => {
  const password = "  migration password  ";
  const credential = await createLockMasterCredential(password);
  const rawKey = crypto.getRandomValues(new Uint8Array(32));
  await local.set({ [WRAPPED_KEY]: await createV3Envelope(password, rawKey) });

  await unlockDataEncryption(password, credential);
  const migrated = (await local.get([WRAPPED_KEY]))[WRAPPED_KEY];
  assert.equal(migrated.version, 4);
  await lockDataEncryption();
  await assert.rejects(() => unlockDataEncryption(password.trim(), credential));
  await unlockDataEncryption(password, credential);
  assert.deepEqual(base64ToBytes((await session.get([SESSION_KEY]))[SESSION_KEY]), rawKey);
});

test("更新主密码、关闭保护和重新启用都会保持 v4 包装可用", async () => {
  const currentPassword = "current password";
  const nextPassword = "next password";
  const currentCredential = await createLockMasterCredential(currentPassword);
  const nextCredential = await createLockMasterCredential(nextPassword);
  const rawKey = crypto.getRandomValues(new Uint8Array(32));
  await local.set({ [LEGACY_KEY]: bytesToBase64(rawKey) });

  await unlockDataEncryption(currentPassword, currentCredential);
  await rewrapDataEncryption(
    currentPassword,
    currentCredential,
    nextPassword,
    nextCredential
  );
  await lockDataEncryption();

  await assert.rejects(() => unlockDataEncryption(currentPassword, currentCredential));
  await unlockDataEncryption(nextPassword, nextCredential);
  assert.deepEqual(
    base64ToBytes((await session.get([SESSION_KEY]))[SESSION_KEY]),
    rawKey
  );

  await disableDataEncryption(nextPassword, nextCredential);
  let stored = await local.get([WRAPPED_KEY, LEGACY_KEY]);
  assert.equal(stored[WRAPPED_KEY], undefined);
  assert.deepEqual(base64ToBytes(stored[LEGACY_KEY]), rawKey);
  assert.deepEqual(
    base64ToBytes((await session.get([SESSION_KEY]))[SESSION_KEY]),
    rawKey
  );

  // 关闭保护后冷启动仍读取原密钥，再次启用不能生成替代密钥。
  await lockDataEncryption();
  await resetDataStoreRuntimeForTests();
  await unlockDataEncryption(nextPassword, nextCredential);
  stored = await local.get([WRAPPED_KEY, LEGACY_KEY]);
  assert.equal(stored[WRAPPED_KEY].version, 4);
  assert.equal(stored[LEGACY_KEY], undefined);
  assert.deepEqual(
    base64ToBytes((await session.get([SESSION_KEY]))[SESSION_KEY]),
    rawKey
  );
});

test("管理工作区迁移后裸密钥删除且设置与备份只在解锁时可读", async () => {
  const key = "pass.web.workspace.bridge.v1";
  const raw = crypto.getRandomValues(new Uint8Array(32));
  const cryptoKey = await crypto.subtle.importKey("raw", raw, "AES-GCM", false, ["encrypt"]);
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const payload = { data: { accounts: [{ password: "synthetic-workspace-secret" }] }, revision: 3 };
  const cipher = await crypto.subtle.encrypt({ name: "AES-GCM", iv: nonce, additionalData: new TextEncoder().encode(key) },
    cryptoKey, new TextEncoder().encode(JSON.stringify(payload)));
  await local.set({
    [key]: { version: 1, nonceBase64: bytesToBase64(nonce), ciphertextBase64: bytesToBase64(new Uint8Array(cipher)) },
    "pass.web.workspace.bridge.dataKey.v1": bytesToBase64(raw),
  });
  await migrateWorkspaceProtection();
  assert.deepEqual(await readWorkspaceValue(key), payload);
  const migrated = await local.get([key, "pass.web.workspace.bridge.dataKey.v1", "pass.web.workspace.protectionBackup.v2"]);
  assert.equal(migrated[key].version, 2);
  assert.equal(migrated["pass.web.workspace.bridge.dataKey.v1"], undefined);
  assert.equal(migrated["pass.web.workspace.protectionBackup.v2"].version, 2);
  assert.ok(!JSON.stringify(migrated).includes("synthetic-workspace-secret"));
  const password = " workspace master ";
  const credential = await createLockMasterCredential(password);
  await unlockDataEncryption(password, credential);
  await writeWorkspaceValue("pass.web.workspace.sync.v1", { syncSettings: { authToken: "synthetic-token" } });
  await lockDataEncryption();
  await assert.rejects(() => readWorkspaceValue(key), /锁定/);
  await assert.rejects(() => unlockDataEncryption("workspace master", credential));
  await unlockDataEncryption(password, credential);
  assert.deepEqual(await readWorkspaceValue(key), payload);
  assert.equal((await readWorkspaceValue("pass.web.workspace.sync.v1")).syncSettings.authToken, "synthetic-token");
});

test("工作区认证失败不能删除唯一裸密钥或覆盖旧密文", async () => {
  const key = "pass.web.workspace.bridge.v1";
  const corrupt = { version: 1, nonceBase64: bytesToBase64(new Uint8Array(12)), ciphertextBase64: bytesToBase64(new Uint8Array(32)) };
  const raw = bytesToBase64(crypto.getRandomValues(new Uint8Array(32)));
  await local.set({ [key]: corrupt, "pass.web.workspace.bridge.dataKey.v1": raw });
  await assert.rejects(() => migrateWorkspaceProtection());
  const after = await local.get([key, "pass.web.workspace.bridge.dataKey.v1"]);
  assert.deepEqual(after[key], corrupt);
  assert.equal(after["pass.web.workspace.bridge.dataKey.v1"], raw);
});

test("启用关闭保护同批提交状态和包装，冷启动继续使用原数据", async () => {
  const password = " atomic master ";
  const credential = await createLockMasterCredential(password);
  await setAccounts([{ recordId: "atomic-account", password: "synthetic-atomic" }]);
  await enableDataProtection(password, credential);
  const protectedState = await local.get([LEGACY_KEY, WRAPPED_KEY, "pass.lock.enabled", "pass.lock.masterCredential.v1"]);
  assert.equal(protectedState[LEGACY_KEY], undefined);
  assert.equal(protectedState[WRAPPED_KEY].version, 4);
  assert.equal(protectedState["pass.lock.enabled"], true);
  assert.deepEqual(protectedState["pass.lock.masterCredential.v1"], credential);
  await lockDataEncryption();
  await resetDataStoreRuntimeForTests();
  await assert.rejects(() => getAccounts(), /锁定/);
  await unlockDataEncryption(password, credential);
  assert.equal((await getAccounts())[0].password, "synthetic-atomic");
  await disableDataEncryption(password, credential);
  await lockDataEncryption();
  await resetDataStoreRuntimeForTests();
  assert.equal((await getAccounts())[0].password, "synthetic-atomic");
  assert.equal((await local.get(["pass.lock.enabled"]))["pass.lock.enabled"], false);
});

test("迁移标记已存在时仍会转换 Safari 新来源中的旧集合", async () => {
  await new Promise((resolve, reject) => {
    const request = indexedDB.deleteDatabase("pass.local.db.v1");
    request.onsuccess = () => resolve();
    request.onerror = () => reject(request.error);
    request.onblocked = () => reject(new Error("数据库删除被阻塞"));
  });
  const database = await new Promise((resolve, reject) => {
    const request = indexedDB.open("pass.local.db.v1", 1);
    request.onupgradeneeded = () => {
      request.result.createObjectStore("collections", { keyPath: "key" });
    };
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
  await new Promise((resolve, reject) => {
    const transaction = database.transaction("collections", "readwrite");
    transaction.objectStore("collections").put({
      key: "accounts",
      value: [{ accountId: "safari-origin-account", username: "user@example.com" }],
    });
    transaction.oncomplete = resolve;
    transaction.onerror = () => reject(transaction.error);
    transaction.onabort = () => reject(transaction.error);
  });
  database.close();

  await local.set({ "pass.data.migratedToIndexedDb.v1": true });
  assert.deepEqual(await getAccounts(), [
    { accountId: "safari-origin-account", username: "user@example.com" },
  ]);
  const migratedRow = await readEncryptedCollectionRow("accounts");
  assert.equal(migratedRow.version, 1);
  assert.equal(typeof migratedRow.nonceBase64, "string");
  assert.equal(typeof migratedRow.ciphertextBase64, "string");
});

test("旧集合迁移按稳定 recordId 合并，不能按历史 accountId 误合并", async () => {
  await local.set({
    "pass.accounts": [
      { accountId: "legacy-shared", recordId: "record-a", username: "first", updatedAtMs: 1 },
      { accountId: "legacy-shared", recordId: "record-b", username: "second", updatedAtMs: 2 },
    ],
  });
  assert.deepEqual(
    (await getAccounts()).map((account) => account.recordId),
    ["record-a", "record-b"],
  );

  await local.set({
    "pass.accounts": [
      { accountId: "old-account", recordId: "record-a", username: "old", updatedAtMs: 3 },
      { accountId: "new-account", recordId: "record-a", username: "new", updatedAtMs: 4 },
    ],
  });
  await resetDataStoreRuntimeForTests();
  assert.deepEqual(
    (await getAccounts()).map((account) => account.username),
    ["new", "second"],
  );
});

test("安全快照使用 IndexedDB 加密存储，并迁移后删除旧明文副本", async () => {
  const secretPayload = {
    accounts: [{ recordId: "secret-record", password: "do-not-leak" }],
    passkeys: [],
    folders: [],
  };
  await setSafetySnapshots([{ createdAtMs: 100, reason: "旧快照", payload: secretPayload }]);
  const row = await readEncryptedCollectionRow("syncSafetySnapshots");
  assert.equal(row.version, 1);
  assert.equal(JSON.stringify(row).includes("do-not-leak"), false);
  const storedSnapshot = (await getSafetySnapshots())[0];
  assert.deepEqual(storedSnapshot.payload, secretPayload);
  assert.equal(storedSnapshot.id, "sync-snapshot-100");
  assert.equal((await local.get([LEGACY_SNAPSHOTS_KEY]))[LEGACY_SNAPSHOTS_KEY], undefined);

  await local.set({
    [LEGACY_SNAPSHOTS_KEY]: [{ createdAtMs: 200, reason: "迁移快照", payload: secretPayload }],
  });
  const migrated = await getSafetySnapshots();
  assert.equal(migrated[0].createdAtMs, 200);
  assert.equal(migrated[0].id, "sync-snapshot-200");
  assert.equal((await local.get([LEGACY_SNAPSHOTS_KEY]))[LEGACY_SNAPSHOTS_KEY], undefined);
  const migratedRow = await readEncryptedCollectionRow("syncSafetySnapshots");
  assert.equal(JSON.stringify(migratedRow).includes("do-not-leak"), false);
});

test("同步 outbox 在 IndexedDB 中加密保存，并按远端覆盖旧任务", async () => {
  await setSyncOutbox([
    { targetKey: "server|https://sync.example", payload: { accounts: [{ password: "queued-secret" }] }, createdAtMs: 1, attempts: 1, lastError: "offline" },
    { targetKey: "server|https://sync.example", payload: { accounts: [{ password: "latest-secret" }] }, createdAtMs: 2, attempts: 2, lastError: "timeout" },
    { targetKey: "webdav|https://dav.example", payload: { accounts: [] }, attempts: "not-a-number", nextRetryAtMs: -1 },
  ]);
  const outbox = await getSyncOutbox();
  assert.equal(outbox.length, 2);
  const server = outbox.find((item) => item.targetKey === "server|https://sync.example");
  assert.equal(server.attempts, 2);
  const sanitized = outbox.find((item) => item.targetKey === "webdav|https://dav.example");
  assert.equal(sanitized.attempts, 0);
  assert.equal(sanitized.nextRetryAtMs, 0);
  const row = await readEncryptedCollectionRow("syncOutbox");
  assert.equal(JSON.stringify(row).includes("latest-secret"), false);
});

test("同步秘密迁移到加密数据库后，锁定状态无法读取且明文键被删除", async () => {
  const password = "sync secrets password";
  const credential = await createLockMasterCredential(password);
  await unlockDataEncryption(password, credential);
  await local.set({
    [WEBDAV_PASSWORD_KEY]: "webdav secret",
    [SERVER_TOKEN_KEY]: "server secret",
    [SYNC_ENCRYPTION_KEY]: "sync secret",
  });

  const migrated = await migrateLegacySyncSecrets();
  assert.deepEqual(migrated, {
    webdavPassword: "webdav secret",
    serverToken: "server secret",
    encryptionKey: "sync secret",
    previousEncryptionKey: "",
  });
  const plaintext = await local.get([
    WEBDAV_PASSWORD_KEY,
    SERVER_TOKEN_KEY,
    SYNC_ENCRYPTION_KEY,
  ]);
  assert.deepEqual(plaintext, {});
  const encryptedRow = await readEncryptedCollectionRow("syncSecrets");
  assert.equal(encryptedRow.version, 1);
  assert.equal(JSON.stringify(encryptedRow).includes("webdav secret"), false);
  assert.equal(JSON.stringify(encryptedRow).includes("server secret"), false);
  assert.equal(JSON.stringify(encryptedRow).includes("sync secret"), false);

  await lockDataEncryption();
  await assert.rejects(() => getSyncSecrets(), /扩展已锁定/);

  await unlockDataEncryption(password, credential);
  assert.deepEqual(await getSyncSecrets(), migrated);
  await setSyncSecrets({
    ...migrated,
    serverToken: "updated token",
    previousEncryptionKey: "previous sync secret",
  });
  const updated = await getSyncSecrets();
  assert.equal(updated.serverToken, "updated token");
  assert.equal(updated.previousEncryptionKey, "previous sync secret");
});

test("同步秘密旧密钥失配时仍可从旧明文键恢复并完成初始化", async () => {
  const oldRawKey = crypto.getRandomValues(new Uint8Array(32));
  const currentRawKey = crypto.getRandomValues(new Uint8Array(32));
  await local.set({ [LEGACY_KEY]: bytesToBase64(oldRawKey) });
  await setSyncSecrets({
    webdavPassword: "stale webdav",
    serverToken: "stale server",
    encryptionKey: "stale encryption",
  });
  await lockDataEncryption();

  await local.set({
    [LEGACY_KEY]: bytesToBase64(currentRawKey),
    [WEBDAV_PASSWORD_KEY]: "recovered webdav",
    [SERVER_TOKEN_KEY]: "recovered server",
    [SYNC_ENCRYPTION_KEY]: "recovered encryption",
  });

  const migrated = await migrateLegacySyncSecrets();
  assert.deepEqual(migrated, {
    webdavPassword: "recovered webdav",
    serverToken: "recovered server",
    encryptionKey: "recovered encryption",
    previousEncryptionKey: "",
  });
  assert.deepEqual(await getSyncSecrets(), migrated);
  assert.deepEqual(await local.get([
    WEBDAV_PASSWORD_KEY,
    SERVER_TOKEN_KEY,
    SYNC_ENCRYPTION_KEY,
  ]), {});
});

test("同步秘密集合损坏且没有旧凭据时拒绝覆盖原始数据", async () => {
  const password = "unreadable sync secrets password";
  const credential = await createLockMasterCredential(password);
  const originalRawKey = crypto.getRandomValues(new Uint8Array(32));
  await local.set({ [LEGACY_KEY]: bytesToBase64(originalRawKey) });
  await setSyncSecrets({
    webdavPassword: "original webdav",
    serverToken: "original server",
    encryptionKey: "original encryption",
  });
  const before = await readEncryptedCollectionRow("syncSecrets");

  await lockDataEncryption();
  await local.set({ [LEGACY_KEY]: bytesToBase64(crypto.getRandomValues(new Uint8Array(32))) });

  await assert.rejects(
    () => migrateLegacySyncSecrets(),
    (error) => error?.code === "SYNC_SECRETS_UNREADABLE"
  );
  const after = await readEncryptedCollectionRow("syncSecrets");
  assert.deepEqual(after, before);
  assert.deepEqual(await local.get([
    WEBDAV_PASSWORD_KEY,
    SERVER_TOKEN_KEY,
    SYNC_ENCRYPTION_KEY,
  ]), {});
});
