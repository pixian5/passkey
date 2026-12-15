package com.pass.credentialprovider

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import androidx.work.Constraints
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.NetworkType
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.security.KeyStore
import java.security.MessageDigest
import java.util.Base64
import java.util.UUID
import java.util.concurrent.TimeUnit
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

internal class SyncCapacityException(val bytes: Int, val limit: Long) :
    IllegalStateException("同步包 $bytes 字节，目标公布上限 $limit 字节。已保留本地数据，调整容量后点立即同步。")

/** 自动同步凭据仅以设备 Keystore 包装保存，主密码不会进入偏好或日志。 */
object AndroidSync {
    private const val ALIAS = "pass.background.sync.v1"
    private const val NAME = "pass-periodic-sync"
    private const val MAX_BYTES = 32 * 1024 * 1024

    private fun deviceKey(): javax.crypto.SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey(ALIAS, null) as? javax.crypto.SecretKey)?.let { return it }
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").run {
            init(KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM).setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE).build())
            generateKey()
        }
    }

    fun configure(context: Context, master: String, endpoint: String, token: String, syncKey: String) {
        validateEndpoint(endpoint)
        require(Base64.getUrlDecoder().decode(syncKey).size == 32) { "后台同步需要 256 位同步密钥" }
        AndroidVault.load(context, master)
        val config = JSONObject().put("master", master).put("endpoint", endpoint.trimEnd('/'))
            .put("token", token).put("syncKey", syncKey).toString().toByteArray()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply { init(Cipher.ENCRYPT_MODE, deviceKey()) }
        try {
            context.getSharedPreferences("pass-sync", Context.MODE_PRIVATE).edit()
                .remove("capacityPaused")
                .putString("nonce", Base64.getEncoder().encodeToString(cipher.iv))
                .putString("sealed", Base64.getEncoder().encodeToString(cipher.doFinal(config))).commit()
        } finally { config.fill(0) }
        val work = PeriodicWorkRequestBuilder<AndroidSyncWorker>(15, TimeUnit.MINUTES)
            .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build()).build()
        WorkManager.getInstance(context).enqueueUniquePeriodicWork(NAME, ExistingPeriodicWorkPolicy.UPDATE, work)
    }

    fun disable(context: Context) {
        WorkManager.getInstance(context).cancelUniqueWork(NAME)
        context.getSharedPreferences("pass-sync", Context.MODE_PRIVATE).edit().clear().commit()
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        if (store.containsAlias(ALIAS)) store.deleteEntry(ALIAS)
    }

    @Synchronized
    fun syncConfigured(context: Context, automatic: Boolean = false) {
        val prefs = context.getSharedPreferences("pass-sync", Context.MODE_PRIVATE)
        // 暂停状态跨进程持久化，手动同步始终重新获取当前上限。
        if (automatic && prefs.getBoolean("capacityPaused", false)) return
        val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply {
            init(Cipher.DECRYPT_MODE, deviceKey(), GCMParameterSpec(128,
                Base64.getDecoder().decode(prefs.getString("nonce", "")!!)))
        }
        val plain = cipher.doFinal(Base64.getDecoder().decode(prefs.getString("sealed", "")!!))
        try {
            val config = JSONObject(String(plain, Charsets.UTF_8))
            synchronize(context, config.getString("master"), config.getString("endpoint"),
                config.getString("token"), config.getString("syncKey"))
            prefs.edit().remove("capacityPaused").commit()
        } catch (error: SyncCapacityException) {
            prefs.edit().putBoolean("capacityPaused", true).commit()
            android.util.Log.w("PassSync", "PAYLOAD_TOO_LARGE bytes=${error.bytes} limit=${error.limit} paused=true")
            throw error
        } finally { plain.fill(0) }
    }

    fun validateEndpoint(endpoint: String) {
        val uri = URI(endpoint)
        require(uri.scheme == "https" && !uri.host.isNullOrBlank() && uri.rawUserInfo == null &&
            uri.rawQuery == null && uri.rawFragment == null) { "同步服务器必须使用有效 HTTPS 地址" }
    }

    private fun connection(endpoint: String, token: String, method: String): HttpURLConnection =
        (URL(endpoint.trimEnd('/') + "/v2/sync/state").openConnection() as HttpURLConnection).apply {
            requestMethod = method
            instanceFollowRedirects = false
            connectTimeout = 10000
            readTimeout = 15000
            if (token.isNotBlank()) setRequestProperty("Authorization", "Bearer $token")
        }

    private fun download(connection: HttpURLConnection): String {
        val bytes = connection.inputStream.use { it.readNBytes(MAX_BYTES + 1) }
        require(bytes.size <= MAX_BYTES) { "同步响应过大" }
        return String(bytes, Charsets.UTF_8)
    }

    internal fun uploadLimit(value: String?): Long = value?.trim()?.toLongOrNull()?.takeIf { it > 0 } ?: 8L * 1024 * 1024

    internal fun checkUpload(bytes: Int, limit: Long, status: Int = 0) {
        if (bytes > limit || status == 413) throw SyncCapacityException(bytes, limit)
    }

    internal fun envelope(payload: JSONObject, syncKey: String): String {
        val key = Base64.getUrlDecoder().decode(syncKey)
        require(key.size == 32)
        val doc = JSONObject().put("schema", "pass.sync.bundle.v2").put("exportedAtMs", System.currentTimeMillis())
            .put("source", JSONObject().put("app", "pass-android").put("formatVersion", 2)).put("payload", payload)
        val bytes = doc.toString().toByteArray()
        try {
            val cipher = Cipher.getInstance("AES/GCM/NoPadding").apply { init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES")) }
            cipher.updateAAD("pass.sync.encrypted.v1".toByteArray())
            val keyId = MessageDigest.getInstance("SHA-256").digest(key).take(8).joinToString("") { "%02x".format(it.toInt() and 255) }
            return JSONObject().put("schema", "pass.sync.encrypted.v1").put("cipher", "AES-256-GCM").put("keyId", "k1-$keyId")
                .put("exportedAtMs", System.currentTimeMillis())
                .put("nonceBase64", Base64.getEncoder().encodeToString(cipher.iv))
                .put("ciphertextBase64", Base64.getEncoder().encodeToString(cipher.doFinal(bytes))).toString()
        } finally { key.fill(0); bytes.fill(0) }
    }

    fun synchronize(context: Context, master: String, endpoint: String, token: String, syncKey: String) {
        validateEndpoint(endpoint)
        synchronized(AndroidVault) {
            // 与保存请求共用互斥；本轮先可靠写入合并结果，再发条件上传，失败由工作队列重试。
            var local = AndroidVault.load(context, master)
            repeat(3) {
                val get = connection(endpoint, token, "GET")
                val remote: JSONObject
                val etag: String?
                val emptyRemote: Boolean
                val limit: Long
                try {
                    limit = uploadLimit(get.getHeaderField("X-Sync-Max-Body-Bytes"))
                    etag = get.getHeaderField("ETag")
                    emptyRemote = get.responseCode == 404
                    remote = if (emptyRemote) JSONObject().put("accounts", org.json.JSONArray())
                        .put("folders", org.json.JSONArray()).put("passkeys", org.json.JSONArray())
                    else { require(get.responseCode == 200) { "同步拉取失败" }; AndroidVaultCrypto.importSyncBundle(download(get), syncKey) }
                    require(get.responseCode == 404 || !etag.isNullOrBlank()) { "同步响应缺少版本，拒绝覆盖" }
                } finally { get.disconnect() }
                val merged = JSONObject(NativeMerge.merge(local.toString(), remote.toString()))
                val safe = JSONObject(NativeMerge.safety(local.toString(), remote.toString(), merged.toString()))
                // 首次空远端不是远端清空；其余使用共享核心安全检查。
                require(safe.optBoolean("safe") || emptyRemote) { "同步安全检查未通过" }
                AndroidVault.save(context, merged, master)
                local = merged
                val put = connection(endpoint, token, "PUT")
                val wire = envelope(merged, syncKey).toByteArray()
                val idempotency = "android-" + UUID.randomUUID().toString()
                try {
                    checkUpload(wire.size, limit)
                    put.setFixedLengthStreamingMode(wire.size)
                    put.doOutput = true
                    put.setRequestProperty("Content-Type", "application/json")
                    put.setRequestProperty("Idempotency-Key", idempotency)
                    put.setRequestProperty(if (etag.isNullOrBlank()) "If-None-Match" else "If-Match", etag ?: "*")
                    put.outputStream.use { it.write(wire) }
                    checkUpload(wire.size, limit, put.responseCode)
                    if (put.responseCode == 412 || put.responseCode == 428) return@repeat
                    require(put.responseCode in 200..299) { "同步上传失败：HTTP ${put.responseCode}" }
                    val receipt = JSONObject(download(put))
                    require(receipt.optBoolean("committed") && receipt.optString("idempotencyKey") == idempotency &&
                        receipt.optString("etag") == put.getHeaderField("ETag") &&
                        receipt.optString("payloadSha256") == put.getHeaderField("X-Payload-Sha256") &&
                        receipt.optLong("revision") == put.getHeaderField("X-Sync-Revision")?.toLongOrNull()) { "同步提交回执校验失败" }
                    return
                } finally { wire.fill(0); put.disconnect() }
            }
            error("同步版本持续冲突，稍后重试")
        }
    }
}

class AndroidSyncWorker(context: Context, parameters: WorkerParameters) : Worker(context, parameters) {
    override fun doWork(): Result = try {
        AndroidSync.syncConfigured(applicationContext, automatic = true)
        Result.success()
    } catch (_: SyncCapacityException) {
        // 本轮结束，之后的周期任务读取暂停标记，不再访问网络。
        Result.success()
    } catch (_: Exception) {
        android.util.Log.w("PassSync", "后台同步未完成，保留本地数据并等待重试")
        Result.retry()
    }
}
