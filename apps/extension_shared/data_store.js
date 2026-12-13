import {
  base64ToBytes,
  bytesToBase64,
  LOCK_PBKDF2_ITERATIONS,
  normalizeLockMasterCredential,
} from "./lock_crypto.js";
import { normalizeSyncOutbox } from "./sync_outbox.js";

const DB_NAME = "pass.local.db.v1";
const DB_VERSION = 1;
const STORE_COLLECTIONS = "collections";

const COLLECTION_ACCOUNTS = "accounts";
const COLLECTION_PASSKEYS = "passkeys";
const COLLECTION_FOLDERS = "folders";
const COLLECTION_LAYOUT = "layout";
const COLLECTION_HISTORY = "history";
const COLLECTION_SYNC_SECRETS = "syncSecrets";
const COLLECTION_SYNC_SAFETY_SNAPSHOTS = "syncSafetySnapshots";
const COLLECTION_SYNC_OUTBOX = "syncOutbox";
// 业务版本与账号、排序等集合在同一事务提交，不受日志和队列写入影响。
const BUSINESS_REVISION_KEY = "businessRevision";
const BUSINESS_COLLECTIONS = [COLLECTION_ACCOUNTS, COLLECTION_PASSKEYS, COLLECTION_FOLDERS, COLLECTION_LAYOUT];
const HISTORY_MAX_ENTRIES = 500;
const SAFETY_SNAPSHOT_MAX_ENTRIES = 5;

const LEGACY_STORAGE_KEY_ACCOUNTS = "pass.accounts";
const LEGACY_STORAGE_KEY_PASSKEYS = "pass.passkeys";
const LEGACY_STORAGE_KEY_FOLDERS = "pass.folders";
const STORAGE_KEY_MIGRATION_DONE = "pass.data.migratedToIndexedDb.v1";
const STORAGE_KEY_ENCRYPTION_KEY = "pass.data.encryptionKey.v1";
const STORAGE_KEY_WRAPPED_ENCRYPTION_KEY = "pass.data.wrappedEncryptionKey.v2";
const STORAGE_KEY_SESSION_ENCRYPTION_KEY = "pass.data.sessionEncryptionKey.v2";
const LEGACY_STORAGE_KEY_SYNC_WEBDAV_PASSWORD = "pass.sync.webdav.password.v2";
const LEGACY_STORAGE_KEY_SYNC_SERVER_TOKEN = "pass.sync.server.token.v2";
const LEGACY_STORAGE_KEY_SYNC_ENCRYPTION_KEY = "pass.sync.encryptionKey.v1";
const LEGACY_STORAGE_KEY_LOCAL_SAFETY_SNAPSHOTS = "pass.localSafetySnapshots.v1";
const LEGACY_DATA_KEY_WRAP_AAD = "pass.data.encryptionKey.v2";
const LEGACY_DATA_KEY_WRAP_AAD_V3 = "pass.data.encryptionKey.v3";
const DATA_KEY_WRAP_AAD = "pass.data.encryptionKey.v4";
const DATA_KEY_WRAP_VERSION = 4;
const DATA_KEY_WRAP_KDF = "PBKDF2-SHA-256";
const DATA_KEY_WRAP_SALT_BYTES = 16;
const WORKSPACE_KEYS = [
  "pass.web.workspace.bridge.v1", "pass.web.workspace.prefs.v1",
  "pass.web.workspace.sync.v1", "pass.web.workspace.provision.v1",
];
const WORKSPACE_RAW_KEY = "pass.web.workspace.bridge.dataKey.v1";
const WORKSPACE_LEGACY_LOCK = "pass.web.workspace.lock.v1";
const WORKSPACE_BACKUP_KEY = "pass.web.workspace.protectionBackup.v2";
export const STORAGE_KEY_DATA_BUMP = "pass.data.bump.v1";

let dbPromise = null;
let readyPromise = null;
let unlockedEncryptionKey = null;
// Several collections are initialized in parallel. Keep the first key load or
// creation serialized so concurrent callers cannot mint different keys and
// encrypt different collections with them.
let encryptionKeyPromise = null;

// History is intentionally descriptive, never a second copy of vault secrets.
// This also migrates legacy entries when they are next read.
export function sanitizeHistoryAction(value) {
  const action = String(value || "").trim();
  if (!action) return "";
  // Normalize fullwidth and halfwidth colon separators used by older history text.
  const normalized = action.replace(/:/g, "：");
  if (/(创建账号|created account)\s*[（(][\s\S]*?(密码改为|password\s*(?:changed|to)|password was set to)[\s\S]*?[）)]/i.test(normalized)) {
    return "新建账号";
  }
  const separator = normalized.indexOf("：");
  const prefix = separator >= 0 ? `${normalized.slice(0, separator)}：` : "";
  if (/(密码改为|password\s*(?:changed|to)|password was set to)/i.test(normalized)) {
    return `${prefix}密码已修改`;
  }
  if (/(TOTP\s*改为|totp\s*(?:changed|to)|otp\s*(?:changed|to))/i.test(normalized)) {
    return `${prefix}TOTP 已修改`;
  }
  if (/(恢复码改为|recovery(?:\s*codes?)?\s*(?:changed|to))/i.test(normalized)) {
    return `${prefix}恢复码已修改`;
  }
  if (/(备注改为|note\s*(?:changed|to)|notes?\s*(?:changed|to))/i.test(normalized)) {
    return `${prefix}备注已修改`;
  }
  return action;
}

function requestAsPromise(request) {
  return new Promise((resolve, reject) => {
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error || new Error("IndexedDB request failed"));
  });
}

function openDatabase() {
  if (dbPromise) return dbPromise;
  dbPromise = new Promise((resolve, reject) => {
    const request = indexedDB.open(DB_NAME, DB_VERSION);
    request.onupgradeneeded = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains(STORE_COLLECTIONS)) {
        db.createObjectStore(STORE_COLLECTIONS, { keyPath: "key" });
      }
    };
    request.onsuccess = () => {
      const db = request.result;
      db.onversionchange = () => {
        db.close();
        dbPromise = null;
      };
      resolve(db);
    };
    request.onerror = () => {
      dbPromise = null;
      reject(request.error || new Error("Failed to open IndexedDB"));
    };
    request.onblocked = () => {
      dbPromise = null;
      reject(new Error("Failed to open IndexedDB: blocked"));
    };
  }).catch((error) => {
    dbPromise = null;
    throw error;
  });
  return dbPromise;
}

async function readCollection(key) {
  const db = await openDatabase();
  const tx = db.transaction(STORE_COLLECTIONS, "readonly");
  const store = tx.objectStore(STORE_COLLECTIONS);
  const row = await requestAsPromise(store.get(key));
  if (!row) return [];
  if (Array.isArray(row.value)) {
    await writeCollection(key, row.value);
    return row.value;
  }
  return decodeCollectionRow(key, row);
}

async function decodeCollectionRow(key, row) {
  if (!row) return [];
  if (Array.isArray(row.value)) return row.value;
  if (Number(row.version) !== 1 || !row.nonceBase64 || !row.ciphertextBase64) {
    throw new Error(`IndexedDB 集合格式无效: ${key}`);
  }
  const cryptoKey = await loadOrCreateEncryptionKey();
  let plaintext;
  try {
    plaintext = await crypto.subtle.decrypt(
      { name: "AES-GCM", iv: base64ToBytes(row.nonceBase64), additionalData: new TextEncoder().encode(key) },
      cryptoKey,
      base64ToBytes(row.ciphertextBase64)
    );
  } catch (error) {
    // History is auxiliary data. A stale browser-origin key must not prevent
    // the account store from starting; the next history write uses the current key.
    if (key === COLLECTION_HISTORY && String(error?.name || "") === "OperationError") return [];
    throw error;
  }
  const decoded = JSON.parse(new TextDecoder().decode(plaintext));
  return Array.isArray(decoded) ? decoded : [];
}

async function writeCollection(key, value) {
  await writeCollectionRows([{ key, value }]);
}

async function encryptCollectionRow(key, value) {
  const cryptoKey = await loadOrCreateEncryptionKey();
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const plaintext = new TextEncoder().encode(JSON.stringify(Array.isArray(value) ? value : []));
  const ciphertext = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv: nonce, additionalData: new TextEncoder().encode(key) },
    cryptoKey,
    plaintext
  );
  return {
    key,
    version: 1,
    nonceBase64: bytesToBase64(nonce),
    ciphertextBase64: bytesToBase64(new Uint8Array(ciphertext)),
  };
}

async function writeCollectionRows(entries, expectedRevision = null) {
  const rows = await Promise.all(entries.map((entry) => encryptCollectionRow(entry.key, entry.value)));
  const db = await openDatabase();
  const tx = db.transaction(STORE_COLLECTIONS, "readwrite");
  const store = tx.objectStore(STORE_COLLECTIONS);
  const changesBusinessData = entries.some((entry) => BUSINESS_COLLECTIONS.includes(entry.key));
  let revision = null;
  let conflict = null;
  return await new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve(revision);
    tx.onerror = () => reject(tx.error || new Error("IndexedDB transaction failed"));
    tx.onabort = () => reject(conflict || tx.error || new Error("IndexedDB transaction aborted"));
    if (!changesBusinessData) {
      for (const row of rows) store.put(row);
      return;
    }
    const request = store.get(BUSINESS_REVISION_KEY);
    request.onsuccess = () => {
      const current = Number(request.result?.revision) || 0;
      if (expectedRevision != null && current !== expectedRevision) {
        conflict = new Error("同步期间本地数据已变化，已保留最新编辑，请重新同步");
        conflict.code = "LOCAL_CHANGED";
        tx.abort();
        return;
      }
      revision = current + 1;
      for (const row of rows) store.put(row);
      store.put({ key: BUSINESS_REVISION_KEY, revision });
    };
  });
}

async function loadOrCreateEncryptionKey() {
  if (unlockedEncryptionKey) return unlockedEncryptionKey;
  if (encryptionKeyPromise) return encryptionKeyPromise;
  encryptionKeyPromise = (async () => {
    if (unlockedEncryptionKey) return unlockedEncryptionKey;
    const session = await chrome.storage.session.get([STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
    const sessionKey = base64ToBytes(session[STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
    if (sessionKey.length === 32) {
      unlockedEncryptionKey = await crypto.subtle.importKey("raw", sessionKey, "AES-GCM", false, ["encrypt", "decrypt"]);
      return unlockedEncryptionKey;
    }

    const stored = await chrome.storage.local.get([
      STORAGE_KEY_ENCRYPTION_KEY,
      STORAGE_KEY_WRAPPED_ENCRYPTION_KEY,
    ]);
    if (stored[STORAGE_KEY_WRAPPED_ENCRYPTION_KEY]) {
      throw new Error("扩展已锁定，无法读取本地数据");
    }
    let rawKey = base64ToBytes(stored[STORAGE_KEY_ENCRYPTION_KEY]);
    if (rawKey.length !== 32) {
      // Never mint a replacement key when encrypted collections already exist —
      // that would permanently brick the vault. Only mint on a truly empty store.
      if (await hasEncryptedCollections()) {
        throw new Error("本地数据密钥缺失，请恢复密钥或从备份导入");
      }
      rawKey = crypto.getRandomValues(new Uint8Array(32));
      await chrome.storage.local.set({ [STORAGE_KEY_ENCRYPTION_KEY]: bytesToBase64(rawKey) });
    }
    unlockedEncryptionKey = await crypto.subtle.importKey("raw", rawKey, "AES-GCM", false, ["encrypt", "decrypt"]);
    return unlockedEncryptionKey;
  })().catch((error) => {
    encryptionKeyPromise = null;
    throw error;
  });
  return encryptionKeyPromise;
}

async function hasEncryptedCollections() {
  // Probe with a dedicated connection so module-level dbPromise cannot mask a
  // freshly deleted/recreated database (important for tests and migrations).
  return await new Promise((resolve) => {
    const request = indexedDB.open(DB_NAME, DB_VERSION);
    request.onupgradeneeded = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains(STORE_COLLECTIONS)) {
        db.createObjectStore(STORE_COLLECTIONS, { keyPath: "key" });
      }
    };
    request.onerror = () => resolve(false);
    request.onsuccess = () => {
      const db = request.result;
      try {
        const tx = db.transaction(STORE_COLLECTIONS, "readonly");
        const store = tx.objectStore(STORE_COLLECTIONS);
        const getAll = store.getAll();
        getAll.onsuccess = () => {
          const rows = Array.isArray(getAll.result) ? getAll.result : [];
          db.close();
          resolve(rows.some((row) => {
            return row
              && Number(row.version) === 1
              && row.nonceBase64
              && row.ciphertextBase64;
          }));
        };
        getAll.onerror = () => {
          db.close();
          resolve(false);
        };
      } catch {
        try { db.close(); } catch { /* ignore */ }
        resolve(false);
      }
    };
  });
}

/** Test-only helper: drop cached DB handles after indexedDB.deleteDatabase. */
export async function resetDataStoreRuntimeForTests() {
  unlockedEncryptionKey = null;
  encryptionKeyPromise = null;
  readyPromise = null;
  if (dbPromise) {
    try {
      const db = await dbPromise;
      db.close();
    } catch {
      // Ignore.
    }
  }
  dbPromise = null;
}

export async function unlockDataEncryption(password, rawCredential) {
  const credential = normalizeLockMasterCredential(rawCredential);
  if (!credential) throw new Error("主密码凭据无效");
  const stored = await chrome.storage.local.get([
    STORAGE_KEY_ENCRYPTION_KEY,
    STORAGE_KEY_WRAPPED_ENCRYPTION_KEY,
  ]);
  let rawKey = null;
  const wrapped = stored[STORAGE_KEY_WRAPPED_ENCRYPTION_KEY];
  if (wrapped) {
    if (Number(wrapped.version) === DATA_KEY_WRAP_VERSION) {
      rawKey = await unwrapDataKey(password, wrapped);
    } else if (Number(wrapped.version) === 3) {
      rawKey = await unwrapV3DataKey(password, wrapped);
      await storeWrappedDataKey(password, rawKey);
    } else if (Number(wrapped.version) === 2) {
      const legacyWrappingKey = await deriveLegacyWrappingKey(
        password,
        base64ToBytes(credential.saltBase64),
        credential.iterations
      );
      rawKey = await unwrapLegacyDataKey(legacyWrappingKey, wrapped);
      await storeWrappedDataKey(password, rawKey);
    } else {
      throw new Error("本地数据密钥格式无效");
    }
  } else {
    const sessionExisting = await chrome.storage.session.get([STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
    const sessionExistingKey = base64ToBytes(sessionExisting[STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
    if (sessionExistingKey.length === 32) {
      // After disableDataEncryption the raw key only lives in session.
      rawKey = sessionExistingKey;
    } else {
      const legacy = base64ToBytes(stored[STORAGE_KEY_ENCRYPTION_KEY]);
      if (legacy.length !== 32 && await hasEncryptedCollections()) {
        throw new Error("本地数据密钥缺失，拒绝生成替代密钥");
      }
      rawKey = legacy.length === 32 ? legacy : crypto.getRandomValues(new Uint8Array(32));
    }
    await storeWrappedDataKey(password, rawKey);
    await chrome.storage.local.remove(STORAGE_KEY_ENCRYPTION_KEY);
  }
  await cacheUnlockedDataKey(rawKey);
  await migrateWorkspaceProtection();
}

export async function enableDataProtection(password, credential) {
  normalizeCredential(credential);
  await loadOrCreateEncryptionKey();
  const stored = await chrome.storage.local.get([STORAGE_KEY_ENCRYPTION_KEY]);
  const session = await chrome.storage.session.get([STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
  const raw = base64ToBytes(stored[STORAGE_KEY_ENCRYPTION_KEY] || session[STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
  if (raw.length !== 32) throw new Error("数据密钥不可用，拒绝启用不完整保护");
  try {
    const wrapped = await createWrappedDataKey(password, raw);
    // 状态、验证器、包装及裸密钥清除同一批提交，避免启用中断形成半保护状态。
    await chrome.storage.local.set({
      [STORAGE_KEY_WRAPPED_ENCRYPTION_KEY]: wrapped,
      [STORAGE_KEY_ENCRYPTION_KEY]: null,
      "pass.lock.masterCredential.v1": credential,
      "pass.lock.enabled": true,
    });
    await chrome.storage.local.remove(STORAGE_KEY_ENCRYPTION_KEY);
    await cacheUnlockedDataKey(raw);
  } finally {
    raw.fill(0);
  }
}

export async function rewrapDataEncryption(currentPassword, currentCredential, nextPassword, nextCredential) {
  await unlockDataEncryption(currentPassword, currentCredential);
  const session = await chrome.storage.session.get([STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
  const rawKey = base64ToBytes(session[STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
  if (rawKey.length !== 32) throw new Error("无法读取已解锁的数据密钥");
  normalizeCredential(nextCredential);
  const wrapped = await createWrappedDataKey(nextPassword, rawKey);
  // 认证凭据与密钥包装一次提交，避免新包装落盘后仍留下旧密码验证器。
  await chrome.storage.local.set({
    [STORAGE_KEY_WRAPPED_ENCRYPTION_KEY]: wrapped,
    "pass.lock.masterCredential.v1": nextCredential,
  });
}

export async function lockDataEncryption() {
  unlockedEncryptionKey = null;
  encryptionKeyPromise = null;
  await chrome.storage.session.remove(STORAGE_KEY_SESSION_ENCRYPTION_KEY);
}

export async function disableDataEncryption(password, rawCredential) {
  // 用户明确关闭主密码保护后保留原数据密钥，冷启动不能生成替代密钥。
  await unlockDataEncryption(password, rawCredential);
  const session = await chrome.storage.session.get([STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
  const rawKey = base64ToBytes(session[STORAGE_KEY_SESSION_ENCRYPTION_KEY]);
  if (rawKey.length !== 32) throw new Error("无法读取已解锁的数据密钥");
  await chrome.storage.local.set({
    [STORAGE_KEY_ENCRYPTION_KEY]: bytesToBase64(rawKey),
    [STORAGE_KEY_WRAPPED_ENCRYPTION_KEY]: null,
    "pass.lock.enabled": false,
  });
  await chrome.storage.local.remove(STORAGE_KEY_WRAPPED_ENCRYPTION_KEY);
  unlockedEncryptionKey = await crypto.subtle.importKey("raw", rawKey, "AES-GCM", false, ["encrypt", "decrypt"]);
  await chrome.storage.session.set({ [STORAGE_KEY_SESSION_ENCRYPTION_KEY]: bytesToBase64(rawKey) });
}

async function encodeWorkspaceValue(key, value) {
  const cryptoKey = await loadOrCreateEncryptionKey();
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const plain = new TextEncoder().encode(JSON.stringify(value));
  try {
    const ciphertext = await crypto.subtle.encrypt({
      name: "AES-GCM", iv: nonce, additionalData: new TextEncoder().encode(key),
    }, cryptoKey, plain);
    return { version: 2, nonceBase64: bytesToBase64(nonce), ciphertextBase64: bytesToBase64(new Uint8Array(ciphertext)) };
  } finally {
    plain.fill(0);
  }
}

async function decodeWorkspaceValue(key, value, legacyRawKey) {
  if (!value?.ciphertextBase64 || !value?.nonceBase64) return value;
  const modern = Number(value.version) === 2;
  const cryptoKey = modern ? await loadOrCreateEncryptionKey()
    : await crypto.subtle.importKey("raw", legacyRawKey, "AES-GCM", false, ["decrypt"]);
  const plain = new Uint8Array(await crypto.subtle.decrypt({
    name: "AES-GCM", iv: base64ToBytes(value.nonceBase64),
    additionalData: new TextEncoder().encode(modern ? key : WORKSPACE_KEYS[0]),
  }, cryptoKey, base64ToBytes(value.ciphertextBase64)));
  try { return JSON.parse(new TextDecoder().decode(plain)); } finally { plain.fill(0); }
}

// 四份工作区密文和加密恢复点一次写入；确认成功后才删除旧裸密钥。
export async function migrateWorkspaceProtection() {
  const stored = await chrome.storage.local.get([...WORKSPACE_KEYS, WORKSPACE_RAW_KEY, WORKSPACE_LEGACY_LOCK]);
  const legacyRaw = base64ToBytes(stored[WORKSPACE_RAW_KEY]);
  const updates = {};
  for (const key of WORKSPACE_KEYS) {
    if (stored[key] === undefined || Number(stored[key]?.version) === 2) continue;
    const plain = await decodeWorkspaceValue(key, stored[key], legacyRaw);
    updates[key] = await encodeWorkspaceValue(key, plain);
  }
  if (Object.keys(updates).length) {
    updates[WORKSPACE_BACKUP_KEY] = await encodeWorkspaceValue(WORKSPACE_BACKUP_KEY, stored);
    await chrome.storage.local.set(updates);
  }
  // 损坏或错误密钥会在上面中止，不能删除唯一恢复依据。
  await chrome.storage.local.remove([WORKSPACE_RAW_KEY, WORKSPACE_LEGACY_LOCK]);
  legacyRaw.fill(0);
}

export async function readWorkspaceValue(key) {
  if (!WORKSPACE_KEYS.includes(key)) throw new Error("工作区键不允许");
  await migrateWorkspaceProtection();
  const stored = await chrome.storage.local.get([key]);
  return stored[key] === undefined ? null : decodeWorkspaceValue(key, stored[key]);
}

export async function writeWorkspaceValue(key, value) {
  if (!WORKSPACE_KEYS.includes(key)) throw new Error("工作区键不允许");
  await migrateWorkspaceProtection();
  await chrome.storage.local.set({ [key]: await encodeWorkspaceValue(key, value) });
}

async function deriveWrappingKey(password, saltBytes, iterations) {
  const keyMaterial = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(String(password || "")),
    "PBKDF2",
    false,
    ["deriveKey"]
  );
  return crypto.subtle.deriveKey(
    {
      name: "PBKDF2",
      hash: "SHA-256",
      salt: saltBytes,
      iterations,
    },
    keyMaterial,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"]
  );
}

// v2/v3 used a trimmed password for the data-key wrapper. Keep this only for
// one-way compatibility migration; all new v4 wrappers preserve every byte.
async function deriveLegacyWrappingKey(password, saltBytes, iterations) {
  return deriveWrappingKey(String(password || "").trim(), saltBytes, iterations);
}

function normalizeCredential(value) {
  const credential = normalizeLockMasterCredential(value);
  if (!credential) throw new Error("主密码凭据无效");
  return credential;
}

async function unwrapLegacyDataKey(wrappingKey, wrapped) {
  if (!wrapped || Number(wrapped.version) !== 2) throw new Error("本地数据密钥格式无效");
  const plaintext = await crypto.subtle.decrypt(
    {
      name: "AES-GCM",
      iv: base64ToBytes(wrapped.nonceBase64),
      additionalData: new TextEncoder().encode(LEGACY_DATA_KEY_WRAP_AAD),
    },
    wrappingKey,
    base64ToBytes(wrapped.ciphertextBase64)
  );
  const rawKey = new Uint8Array(plaintext);
  if (rawKey.length !== 32) throw new Error("本地数据密钥长度无效");
  return rawKey;
}

async function unwrapV3DataKey(password, wrapped) {
  if (!wrapped || Number(wrapped.version) !== 3 ||
      String(wrapped.kdf || "") !== DATA_KEY_WRAP_KDF ||
      Number(wrapped.iterations) !== LOCK_PBKDF2_ITERATIONS) {
    throw new Error("本地数据密钥格式无效");
  }
  const saltBytes = base64ToBytes(wrapped.wrapSaltBase64);
  const nonce = base64ToBytes(wrapped.nonceBase64);
  const ciphertext = base64ToBytes(wrapped.ciphertextBase64);
  if (saltBytes.length !== DATA_KEY_WRAP_SALT_BYTES || nonce.length !== 12 || ciphertext.length !== 48) {
    throw new Error("本地数据密钥格式无效");
  }
  const wrappingKey = await deriveLegacyWrappingKey(password, saltBytes, LOCK_PBKDF2_ITERATIONS);
  const plaintext = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: nonce, additionalData: new TextEncoder().encode(LEGACY_DATA_KEY_WRAP_AAD_V3) },
    wrappingKey,
    ciphertext
  );
  const rawKey = new Uint8Array(plaintext);
  if (rawKey.length !== 32) throw new Error("本地数据密钥长度无效");
  return rawKey;
}

async function unwrapDataKey(password, wrapped) {
  if (!wrapped || Number(wrapped.version) !== DATA_KEY_WRAP_VERSION ||
      String(wrapped.kdf || "") !== DATA_KEY_WRAP_KDF ||
      Number(wrapped.iterations) !== LOCK_PBKDF2_ITERATIONS) {
    throw new Error("本地数据密钥格式无效");
  }
  const saltBytes = base64ToBytes(wrapped.wrapSaltBase64);
  const nonce = base64ToBytes(wrapped.nonceBase64);
  const ciphertext = base64ToBytes(wrapped.ciphertextBase64);
  if (saltBytes.length !== DATA_KEY_WRAP_SALT_BYTES || nonce.length !== 12 || ciphertext.length !== 48) {
    throw new Error("本地数据密钥格式无效");
  }
  const wrappingKey = await deriveWrappingKey(password, saltBytes, LOCK_PBKDF2_ITERATIONS);
  const plaintext = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv: nonce, additionalData: new TextEncoder().encode(DATA_KEY_WRAP_AAD) },
    wrappingKey,
    ciphertext
  );
  const rawKey = new Uint8Array(plaintext);
  if (rawKey.length !== 32) throw new Error("本地数据密钥长度无效");
  return rawKey;
}

async function createWrappedDataKey(password, rawKey) {
  const wrapSalt = crypto.getRandomValues(new Uint8Array(DATA_KEY_WRAP_SALT_BYTES));
  const nonce = crypto.getRandomValues(new Uint8Array(12));
  const wrappingKey = await deriveWrappingKey(password, wrapSalt, LOCK_PBKDF2_ITERATIONS);
  const ciphertext = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv: nonce, additionalData: new TextEncoder().encode(DATA_KEY_WRAP_AAD) },
    wrappingKey,
    rawKey
  );
  return {
      version: DATA_KEY_WRAP_VERSION,
      kdf: DATA_KEY_WRAP_KDF,
      iterations: LOCK_PBKDF2_ITERATIONS,
      wrapSaltBase64: bytesToBase64(wrapSalt),
      nonceBase64: bytesToBase64(nonce),
      ciphertextBase64: bytesToBase64(new Uint8Array(ciphertext)),
  };
}

async function storeWrappedDataKey(password, rawKey) {
  await chrome.storage.local.set({
    [STORAGE_KEY_WRAPPED_ENCRYPTION_KEY]: await createWrappedDataKey(password, rawKey),
    [STORAGE_KEY_ENCRYPTION_KEY]: null,
  });
}

async function cacheUnlockedDataKey(rawKey) {
  await chrome.storage.session.set({ [STORAGE_KEY_SESSION_ENCRYPTION_KEY]: bytesToBase64(rawKey) });
  unlockedEncryptionKey = await crypto.subtle.importKey("raw", rawKey, "AES-GCM", false, ["encrypt", "decrypt"]);
}

async function touchDataBump(reason) {
  try {
    await chrome.storage.local.set({
      [STORAGE_KEY_DATA_BUMP]: Date.now(),
      "pass.data.bumpReason.v1": String(reason || ""),
    });
  } catch {
    // Ignore bump write failures. Data remains persisted in IndexedDB.
  }
}

function legacyCollectionValue(legacy, key) {
  const value = legacy[key];
  return Array.isArray(value) ? value : [];
}

function collectionRecordIdentity(value, collectionKey, index) {
  if (!value || typeof value !== "object") return `index:${index}`;
  const candidates = collectionKey === COLLECTION_ACCOUNTS
    // `accountId` was regenerated by several legacy clients.  It is useful as
    // a final fallback only; `recordId`/`id` are the cross-client identity.
    ? [value.recordId, value.id, value.accountId]
    : collectionKey === COLLECTION_PASSKEYS
      ? [value.credentialIdB64u, value.credentialId, value.id]
      : [value.id, value.folderId];
  const identity = candidates.find((candidate) => String(candidate || "").trim());
  if (!identity) return `index:${index}`;
  const normalized = String(identity).trim();
  return collectionKey === COLLECTION_FOLDERS ? normalized.toLowerCase() : normalized;
}

function collectionRecordUpdatedAt(value) {
  const timestamp = Number(value?.updatedAtMs ?? value?.createdAtMs ?? 0);
  return Number.isFinite(timestamp) ? timestamp : 0;
}

function mergeLegacyCollection(current, legacy, collectionKey) {
  const merged = new Map();
  const order = [];
  const add = (value, index, preferOnEqual) => {
    const identity = collectionRecordIdentity(value, collectionKey, index);
    const existing = merged.get(identity);
    if (!existing) {
      merged.set(identity, { value, updatedAtMs: collectionRecordUpdatedAt(value) });
      order.push(identity);
      return;
    }
    const updatedAtMs = collectionRecordUpdatedAt(value);
    if (updatedAtMs > existing.updatedAtMs || (preferOnEqual && updatedAtMs === existing.updatedAtMs)) {
      merged.set(identity, { value, updatedAtMs });
    }
  };
  legacy.forEach((value, index) => add(value, index, false));
  current.forEach((value, index) => add(value, index, true));
  return order.map((identity) => merged.get(identity).value);
}

async function migrateLegacyCollections(currentCollections, legacy) {
  const collectionPairs = [
    [COLLECTION_ACCOUNTS, currentCollections.accounts, legacyCollectionValue(legacy, LEGACY_STORAGE_KEY_ACCOUNTS)],
    [COLLECTION_PASSKEYS, currentCollections.passkeys, legacyCollectionValue(legacy, LEGACY_STORAGE_KEY_PASSKEYS)],
    [COLLECTION_FOLDERS, currentCollections.folders, legacyCollectionValue(legacy, LEGACY_STORAGE_KEY_FOLDERS)],
  ];
  let changed = false;
  for (const [collectionKey, current, legacyValue] of collectionPairs) {
    if (legacyValue.length === 0) continue;
    const merged = mergeLegacyCollection(current, legacyValue, collectionKey);
    if (JSON.stringify(merged) === JSON.stringify(current)) continue;
    await writeCollection(collectionKey, merged);
    changed = true;
  }
  if (changed) await touchDataBump("legacy-migration");
  return changed;
}

async function readCollectionForMigration(key, legacyValue) {
  try {
    return await readCollection(key);
  } catch (error) {
    // A browser update can leave a collection encrypted with a discarded
    // origin key. If a legacy collection exists, rewrite it with the current key.
    if (legacyValue.length > 0 && String(error?.name || "") === "OperationError") return [];
    throw error;
  }
}

async function migrateLegacyStorageIfNeeded() {
  const legacy = await chrome.storage.local.get([
    LEGACY_STORAGE_KEY_ACCOUNTS,
    LEGACY_STORAGE_KEY_PASSKEYS,
    LEGACY_STORAGE_KEY_FOLDERS,
  ]);
  // Always read the IndexedDB rows before marking migration complete. A browser
  // origin can retain the flag while its new IndexedDB contains only a partial
  // dataset; merge the legacy rows by record timestamp instead of discarding them.
  try {
    const legacyAccounts = legacyCollectionValue(legacy, LEGACY_STORAGE_KEY_ACCOUNTS);
    const legacyPasskeys = legacyCollectionValue(legacy, LEGACY_STORAGE_KEY_PASSKEYS);
    const legacyFolders = legacyCollectionValue(legacy, LEGACY_STORAGE_KEY_FOLDERS);
    const [accounts, passkeys, folders] = await Promise.all([
      readCollectionForMigration(COLLECTION_ACCOUNTS, legacyAccounts),
      readCollectionForMigration(COLLECTION_PASSKEYS, legacyPasskeys),
      readCollectionForMigration(COLLECTION_FOLDERS, legacyFolders),
    ]);
    await migrateLegacyCollections({ accounts, passkeys, folders }, legacy);
  } catch (error) {
    if (String(error?.message || "") === "扩展已锁定，无法读取本地数据") return;
    throw error;
  }
  await chrome.storage.local.set({ [STORAGE_KEY_MIGRATION_DONE]: true });
}

export async function ensureDataStorageReady() {
  if (!readyPromise) {
    readyPromise = (async () => {
      await openDatabase();
      await migrateLegacyStorageIfNeeded();
    })().catch((error) => {
      readyPromise = null;
      throw error;
    });
  }
  return readyPromise;
}

export async function getAccounts() {
  await ensureDataStorageReady();
  return await readCollection(COLLECTION_ACCOUNTS);
}

export async function setAccounts(accounts) {
  await ensureDataStorageReady();
  await writeCollection(COLLECTION_ACCOUNTS, accounts);
  await touchDataBump(COLLECTION_ACCOUNTS);
}

export async function getPasskeys() {
  await ensureDataStorageReady();
  return await readCollection(COLLECTION_PASSKEYS);
}

export async function setPasskeys(passkeys) {
  await ensureDataStorageReady();
  await writeCollection(COLLECTION_PASSKEYS, passkeys);
  await touchDataBump(COLLECTION_PASSKEYS);
}

export async function getFolders() {
  await ensureDataStorageReady();
  return await readCollection(COLLECTION_FOLDERS);
}

export async function setFolders(folders) {
  await ensureDataStorageReady();
  await writeCollection(COLLECTION_FOLDERS, folders);
  await touchDataBump(COLLECTION_FOLDERS);
}

export async function getAllData() {
  return (await getAllDataSnapshot()).payload;
}

export async function getAllDataSnapshot() {
  await ensureDataStorageReady();
  // 一次只读事务取得全部密文及版本，解密在事务结束后执行。
  const db = await openDatabase();
  const tx = db.transaction(STORE_COLLECTIONS, "readonly");
  const store = tx.objectStore(STORE_COLLECTIONS);
  const rows = await Promise.all([...BUSINESS_COLLECTIONS, BUSINESS_REVISION_KEY]
    .map((key) => requestAsPromise(store.get(key))));
  const [accounts, passkeys, folders, layoutRows] = await Promise.all(
    BUSINESS_COLLECTIONS.map((key, index) => decodeCollectionRow(key, rows[index]))
  );
  const layout = layoutRows[0] && typeof layoutRows[0] === "object" ? layoutRows[0] : {};
  const payload = {
    accounts,
    passkeys,
    folders,
    allRegularAccountIds: Array.isArray(layout.allRegularAccountIds) ? layout.allRegularAccountIds : [],
    allRegularOrderUpdatedAtMs: Number(layout.allRegularOrderUpdatedAtMs) || 0,
    allRegularOrderUpdatedDeviceName: String(layout.allRegularOrderUpdatedDeviceName || ""),
    folderOrderIds: Array.isArray(layout.folderOrderIds) ? layout.folderOrderIds : [],
    folderOrderUpdatedAtMs: Number(layout.folderOrderUpdatedAtMs) || 0,
    folderOrderUpdatedDeviceName: String(layout.folderOrderUpdatedDeviceName || ""),
    deviceName: String(layout.deviceName || ""),
  };
  return { payload, revision: Number(rows[BUSINESS_COLLECTIONS.length]?.revision) || 0 };
}

export async function setAllData({
  accounts,
  passkeys,
  folders,
  allRegularAccountIds = [],
  allRegularOrderUpdatedAtMs = 0,
  allRegularOrderUpdatedDeviceName = "",
  folderOrderIds = [],
  folderOrderUpdatedAtMs = 0,
  folderOrderUpdatedDeviceName = "",
  deviceName = "",
}, { expectedRevision = null } = {}) {
  try {
    await ensureDataStorageReady();
  } catch (error) {
    // A previous buggy parallel initialization could leave one collection
    // encrypted with a different key. A complete Web bridge snapshot is an
    // authoritative replacement, so allow it to rewrite all collections
    // instead of blocking forever in the migration read path.
    if (String(error?.name || "") !== "OperationError") throw error;
  }
  const revision = await writeCollectionRows([
    { key: COLLECTION_ACCOUNTS, value: accounts },
    { key: COLLECTION_PASSKEYS, value: passkeys },
    { key: COLLECTION_FOLDERS, value: folders },
    {
      key: COLLECTION_LAYOUT,
      value: [{
        allRegularAccountIds: Array.isArray(allRegularAccountIds) ? allRegularAccountIds : [],
        allRegularOrderUpdatedAtMs: Number(allRegularOrderUpdatedAtMs) || 0,
        allRegularOrderUpdatedDeviceName: String(allRegularOrderUpdatedDeviceName || ""),
        folderOrderIds: Array.isArray(folderOrderIds) ? folderOrderIds : [],
        folderOrderUpdatedAtMs: Number(folderOrderUpdatedAtMs) || 0,
        folderOrderUpdatedDeviceName: String(folderOrderUpdatedDeviceName || ""),
        deviceName: String(deviceName || ""),
      }],
    },
  ], expectedRevision);
  await touchDataBump("all");
  return revision;
}

function normalizeSyncSecrets(value) {
  const source = value && typeof value === "object" ? value : {};
  return {
    webdavPassword: String(source.webdavPassword || ""),
    serverToken: String(source.serverToken || "").trim(),
    encryptionKey: String(source.encryptionKey || "").trim(),
    previousEncryptionKey: String(source.previousEncryptionKey || "").trim(),
  };
}

export async function getSyncSecrets() {
  await ensureDataStorageReady();
  const entries = await readCollection(COLLECTION_SYNC_SECRETS);
  return normalizeSyncSecrets(Array.isArray(entries) ? entries[0] : null);
}

export async function setSyncSecrets(value) {
  await ensureDataStorageReady();
  const normalized = normalizeSyncSecrets(value);
  await writeCollection(COLLECTION_SYNC_SECRETS, [normalized]);
  return normalized;
}

function normalizeSafetySnapshots(value) {
  const normalized = (Array.isArray(value) ? value : [])
    .filter((item) => item && typeof item === "object" && item.payload && typeof item.payload === "object")
    .map((item) => ({
      id: String(item.id || `sync-snapshot-${Number(item.createdAtMs || 0)}`),
      createdAtMs: Number(item.createdAtMs || 0),
      reason: String(item.reason || "同步前备份"),
      payload: item.payload,
    }))
    .filter((item) => Number.isFinite(item.createdAtMs) && item.createdAtMs > 0);
  const unique = new Map();
  for (const snapshot of normalized) {
    if (!unique.has(snapshot.id)) unique.set(snapshot.id, snapshot);
  }
  return [...unique.values()]
    .sort((lhs, rhs) => rhs.createdAtMs - lhs.createdAtMs)
    .slice(0, SAFETY_SNAPSHOT_MAX_ENTRIES);
}

export async function getSafetySnapshots() {
  await ensureDataStorageReady();
  const legacyResult = await chrome.storage.local.get([LEGACY_STORAGE_KEY_LOCAL_SAFETY_SNAPSHOTS]);
  const legacy = normalizeSafetySnapshots(legacyResult[LEGACY_STORAGE_KEY_LOCAL_SAFETY_SNAPSHOTS]);
  let encrypted;
  try {
    encrypted = normalizeSafetySnapshots(await readCollection(COLLECTION_SYNC_SAFETY_SNAPSHOTS));
  } catch (error) {
    if (String(error?.name || "") !== "OperationError" || legacy.length === 0) throw error;
    encrypted = [];
  }
  const merged = normalizeSafetySnapshots([...encrypted, ...legacy]);
  if (legacy.length > 0 || JSON.stringify(merged) !== JSON.stringify(encrypted)) {
    await writeCollection(COLLECTION_SYNC_SAFETY_SNAPSHOTS, merged);
  }
  if (legacyResult[LEGACY_STORAGE_KEY_LOCAL_SAFETY_SNAPSHOTS] !== undefined) {
    await chrome.storage.local.remove(LEGACY_STORAGE_KEY_LOCAL_SAFETY_SNAPSHOTS);
  }
  return merged;
}

export async function setSafetySnapshots(value) {
  await ensureDataStorageReady();
  const normalized = normalizeSafetySnapshots(value);
  await writeCollection(COLLECTION_SYNC_SAFETY_SNAPSHOTS, normalized);
  await chrome.storage.local.remove(LEGACY_STORAGE_KEY_LOCAL_SAFETY_SNAPSHOTS);
  return normalized;
}

export async function getSyncOutbox() {
  await ensureDataStorageReady();
  return normalizeSyncOutbox(await readCollection(COLLECTION_SYNC_OUTBOX));
}

export async function setSyncOutbox(value) {
  await ensureDataStorageReady();
  const normalized = normalizeSyncOutbox(value);
  await writeCollection(COLLECTION_SYNC_OUTBOX, normalized);
  return normalized;
}

export async function migrateLegacySyncSecrets() {
  let existing = normalizeSyncSecrets(null);
  let existingCollectionUnreadable = false;
  try {
    existing = await getSyncSecrets();
  } catch (error) {
    // A browser-origin migration can leave this auxiliary collection encrypted
    // with a discarded origin key. Do not let stale sync credentials prevent
    // the options page or popup from initializing; legacy storage below is
    // still available as the recovery source.
    if (String(error?.name || "") !== "OperationError") throw error;
    existingCollectionUnreadable = true;
  }
  const legacy = await chrome.storage.local.get([
    LEGACY_STORAGE_KEY_SYNC_WEBDAV_PASSWORD,
    LEGACY_STORAGE_KEY_SYNC_SERVER_TOKEN,
    LEGACY_STORAGE_KEY_SYNC_ENCRYPTION_KEY,
  ]);
  const migrated = normalizeSyncSecrets({
    webdavPassword: existing.webdavPassword || legacy[LEGACY_STORAGE_KEY_SYNC_WEBDAV_PASSWORD],
    serverToken: existing.serverToken || legacy[LEGACY_STORAGE_KEY_SYNC_SERVER_TOKEN],
    encryptionKey: existing.encryptionKey || legacy[LEGACY_STORAGE_KEY_SYNC_ENCRYPTION_KEY],
    previousEncryptionKey: existing.previousEncryptionKey,
  });
  const hasLegacyRecoverySecrets = Boolean(
    migrated.webdavPassword || migrated.serverToken || migrated.encryptionKey
  );
  if (existingCollectionUnreadable && !hasLegacyRecoverySecrets) {
    const error = new Error("同步凭据集合无法解密，且没有可用旧凭据；原数据未覆盖");
    error.code = "SYNC_SECRETS_UNREADABLE";
    throw error;
  }
  if (existingCollectionUnreadable || hasLegacyRecoverySecrets) {
    await setSyncSecrets(migrated);
  }
  await chrome.storage.local.remove([
    LEGACY_STORAGE_KEY_SYNC_WEBDAV_PASSWORD,
    LEGACY_STORAGE_KEY_SYNC_SERVER_TOKEN,
    LEGACY_STORAGE_KEY_SYNC_ENCRYPTION_KEY,
  ]);
  return migrated;
}

export async function getHistory() {
  await ensureDataStorageReady();
  const rawEntries = await readCollection(COLLECTION_HISTORY);
  const entries = Array.isArray(rawEntries) ? rawEntries : [];
  const normalized = entries
    .filter((item) => item && typeof item === "object")
    .map((item) => ({
      id: String(item.id || ""),
      timestampMs: Number(item.timestampMs || 0),
      action: sanitizeHistoryAction(item.action),
    }))
    .filter((item) => item.timestampMs > 0 && item.action.trim().length > 0)
    .sort((lhs, rhs) => {
      if (lhs.timestampMs !== rhs.timestampMs) return rhs.timestampMs - lhs.timestampMs;
      return lhs.id.localeCompare(rhs.id);
    });
  const needsMigration = entries.length !== normalized.length || entries.some((item, index) =>
    String(item?.action || "").trim() !== normalized[index]?.action
  );
  if (needsMigration) {
    await writeCollection(COLLECTION_HISTORY, normalized);
    await touchDataBump(COLLECTION_HISTORY);
  }
  return normalized;
}

export async function setHistory(entries) {
  await ensureDataStorageReady();
  const normalized = (Array.isArray(entries) ? entries : [])
    .filter((item) => item && typeof item === "object")
    .map((item) => ({
      id: String(item.id || ""),
      timestampMs: Number(item.timestampMs || 0),
      action: sanitizeHistoryAction(item.action),
    }))
    .filter((item) => item.timestampMs > 0 && item.action.length > 0)
    .sort((lhs, rhs) => {
      if (lhs.timestampMs !== rhs.timestampMs) return rhs.timestampMs - lhs.timestampMs;
      return lhs.id.localeCompare(rhs.id);
    })
    .slice(0, HISTORY_MAX_ENTRIES);
  await writeCollection(COLLECTION_HISTORY, normalized);
  await touchDataBump(COLLECTION_HISTORY);
}

export async function appendHistoryEntry({ timestampMs, action }) {
  const normalizedAction = sanitizeHistoryAction(action);
  if (!normalizedAction) return;
  const ts = Number(timestampMs || Date.now());
  const entry = {
    id: (() => {
      try {
        if (typeof globalThis.crypto?.randomUUID === "function") return globalThis.crypto.randomUUID();
        const bytes = globalThis.crypto.getRandomValues(new Uint8Array(16));
        return Array.from(bytes, (value) => value.toString(16).padStart(2, "0")).join("");
      } catch {
        throw new Error("当前环境不支持安全随机数");
      }
    })(),
    timestampMs: Number.isFinite(ts) && ts > 0 ? ts : Date.now(),
    action: normalizedAction,
  };
  const current = await getHistory();
  await setHistory([entry, ...current]);
}
