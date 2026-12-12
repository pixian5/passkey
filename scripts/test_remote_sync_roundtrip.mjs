// 仅对隔离开发 scope 执行：密文网络交换、条件写入冲突与重复请求确认。
import assert from "node:assert/strict";
import { createCipheriv, createDecipheriv, randomBytes, randomUUID } from "node:crypto";

const url = process.env.PASS_REMOTE_SYNC_URL;
const token = process.env.PASS_REMOTE_SYNC_TOKEN;
assert.ok(url && token, "缺少独立开发同步地址或令牌");
const key = randomBytes(32);
const nonce = randomBytes(12);
const document = { schema: "pass.sync.bundle.v2", exportedAtMs: Date.now(), payload: {
  accounts: [{ recordId: randomUUID(), accountId: "synthetic-network-probe", username: "probe", password: "synthetic-only" }],
  folders: [], passkeys: [], allRegularAccountIds: [], folderOrderIds: [],
}};
const cipher = createCipheriv("aes-256-gcm", key, nonce);
cipher.setAAD(Buffer.from("pass.sync.encrypted.v1"));
const ciphertext = Buffer.concat([cipher.update(JSON.stringify(document)), cipher.final(), cipher.getAuthTag()]);
const envelope = { schema: "pass.sync.encrypted.v1", cipher: "AES-256-GCM", exportedAtMs: Date.now(),
  nonceBase64: nonce.toString("base64"), ciphertextBase64: ciphertext.toString("base64") };
const headers = { Authorization: "Bearer " + token };
const unauthenticated = await fetch(url + "/v2/sync/state");
assert.equal(unauthenticated.status, 401);
const before = await fetch(url + "/v2/sync/state", { headers });
assert.ok(before.status === 200 || before.status === 404);
const etag = before.status === 200 ? before.headers.get("etag") : null;
const requestHeaders = { ...headers, "Content-Type": "application/json", "Idempotency-Key": randomUUID(),
  ...(etag ? { "If-Match": etag } : { "If-None-Match": "*" }) };
const put = () => fetch(url + "/v2/sync/state", { method: "PUT", headers: requestHeaders, body: JSON.stringify(envelope) });
const first = await put();
assert.equal(first.status, 200);
const receipt = await first.json();
assert.equal(receipt.committed, true);
const repeated = await put();
assert.equal(repeated.status, 200);
assert.equal((await repeated.json()).revision, receipt.revision);
const stale = await fetch(url + "/v2/sync/state", { method: "PUT",
  headers: { ...headers, "Content-Type": "application/json", "If-Match": '"synthetic-stale-etag"', "Idempotency-Key": randomUUID() },
  body: JSON.stringify(envelope) });
assert.equal(stale.status, 412);
const read = await fetch(url + "/v2/sync/state", { headers });
assert.equal(read.status, 200);
const stored = await read.json();
const encrypted = Buffer.from(stored.ciphertextBase64, "base64");
const decipher = createDecipheriv("aes-256-gcm", key, Buffer.from(stored.nonceBase64, "base64"));
decipher.setAAD(Buffer.from(stored.schema));
decipher.setAuthTag(encrypted.subarray(-16));
const restored = JSON.parse(Buffer.concat([decipher.update(encrypted.subarray(0, -16)), decipher.final()]).toString());
assert.deepEqual(restored, document);
console.log("PASS_REMOTE_ENCRYPTED_ROUNDTRIP_OK");
console.log("PASS_REMOTE_ETAG_IDEMPOTENCY_AUTH_OK");
