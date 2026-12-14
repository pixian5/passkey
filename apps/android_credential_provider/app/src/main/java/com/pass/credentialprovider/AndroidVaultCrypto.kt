package com.pass.credentialprovider

import org.json.JSONArray
import org.json.JSONObject
import java.nio.charset.StandardCharsets.UTF_8
import java.security.SecureRandom
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.SecretKeyFactory
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.PBEKeySpec
import javax.crypto.spec.SecretKeySpec

/** 主密码保护的 Android 保险库。查询索引不包含密码，索引也由认证附加数据保护。 */
object AndroidVaultCrypto {
    private const val SCHEMA = "pass.android.vault.v1"
    private const val ITERATIONS = 310_000
    private const val MAX_BYTES = 16 * 1024 * 1024
    private val random = SecureRandom()

    private fun encode(bytes: ByteArray) = Base64.getEncoder().encodeToString(bytes)
    private fun decode(value: String) = Base64.getDecoder().decode(value)

    private fun derive(password: String, salt: ByteArray, iterations: Int): ByteArray {
        require(password.isNotEmpty()) { "请输入主密码" }
        require(salt.size == 16 && iterations in ITERATIONS..2_000_000) { "保险库密钥参数无效" }
        val spec = PBEKeySpec(password.toCharArray(), salt, iterations, 256)
        return try {
            SecretKeyFactory.getInstance("PBKDF2WithHmacSHA256").generateSecret(spec).encoded
        } finally {
            spec.clearPassword()
        }
    }

    fun metadata(payload: JSONObject): JSONArray {
        val accounts = payload.optJSONArray("accounts") ?: JSONArray()
        return JSONArray().apply {
            for (index in 0 until accounts.length()) {
                val account = accounts.getJSONObject(index)
                if (account.optBoolean("isDeleted") || account.optBoolean("isPermanentlyDeleted")) continue
                if (account.optString("username").isEmpty() || account.optString("password").isEmpty()) continue
                val id = account.optString("recordId").ifEmpty { account.optString("id") }
                if (id.isEmpty()) continue
                put(JSONObject().put("id", id).put("username", account.optString("username"))
                    .put("sites", account.optJSONArray("sites") ?: JSONArray()))
            }
        }
    }

    fun encrypt(payload: JSONObject, password: String): String {
        val plaintext = payload.toString().toByteArray(UTF_8)
        require(plaintext.size <= MAX_BYTES) { "保险库超过当前大小限制" }
        val salt = ByteArray(16).also(random::nextBytes)
        val nonce = ByteArray(12).also(random::nextBytes)
        val index = encode(JSONObject().put("accounts", metadata(payload)).put("passkeys",
            JSONArray().apply {
                val keys = payload.optJSONArray("passkeys") ?: JSONArray()
                for (i in 0 until keys.length()) {
                    val item = keys.getJSONObject(i)
                    if (!item.optBoolean("isDeleted") && !item.optBoolean("isPermanentlyDeleted")) {
                        put(JSONObject().put("credentialIdB64u", item.optString("credentialIdB64u"))
                            .put("rpId", item.optString("rpId")).put("userName", item.optString("userName"))
                            .put("displayName", item.optString("displayName")))
                    }
                }
            }).toString().toByteArray(UTF_8))
        val key = derive(password, salt, ITERATIONS)
        return try {
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, nonce))
            cipher.updateAAD((SCHEMA + "|" + index).toByteArray(UTF_8))
            JSONObject().put("schema", SCHEMA).put("iterations", ITERATIONS)
                .put("salt", encode(salt)).put("nonce", encode(nonce))
                .put("index", index).put("ciphertext", encode(cipher.doFinal(plaintext))).toString()
        } finally {
            key.fill(0)
            plaintext.fill(0)
        }
    }

    fun decrypt(raw: String, password: String): JSONObject {
        require(raw.length <= MAX_BYTES * 2) { "保险库文件过大" }
        val envelope = JSONObject(raw)
        require(envelope.optString("schema") == SCHEMA) { "不支持的保险库格式" }
        val nonce = decode(envelope.getString("nonce"))
        require(nonce.size == 12) { "保险库随机数无效" }
        val key = derive(password, decode(envelope.getString("salt")), envelope.getInt("iterations"))
        return try {
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, nonce))
            cipher.updateAAD((SCHEMA + "|" + envelope.getString("index")).toByteArray(UTF_8))
            val plaintext = cipher.doFinal(decode(envelope.getString("ciphertext")))
            try { JSONObject(String(plaintext, UTF_8)) } finally { plaintext.fill(0) }
        } finally {
            key.fill(0)
        }
    }

    fun readIndex(raw: String): JSONObject {
        require(raw.length <= MAX_BYTES * 2) { "保险库文件过大" }
        val envelope = JSONObject(raw)
        require(envelope.optString("schema") == SCHEMA) { "不支持的保险库格式" }
        val decoded = String(decode(envelope.getString("index")), UTF_8)
        return if (decoded.startsWith("[")) JSONObject().put("accounts", JSONArray(decoded))
            else JSONObject(decoded)
    }

    fun importSyncBundle(raw: String, syncKey: String): JSONObject {
        require(raw.toByteArray(UTF_8).size <= MAX_BYTES) { "同步包过大" }
        var document = JSONObject(raw)
        if (document.optString("schema") == "pass.sync.encrypted.v1") {
            val key = Base64.getUrlDecoder().decode(syncKey.trim())
            require(key.size == 32) { "请输入正确的同步密钥" }
            val nonce = decode(document.getString("nonceBase64"))
            require(nonce.size == 12) { "同步包随机数无效" }
            try {
                val cipher = Cipher.getInstance("AES/GCM/NoPadding")
                cipher.init(Cipher.DECRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, nonce))
                cipher.updateAAD("pass.sync.encrypted.v1".toByteArray(UTF_8))
                val plaintext = cipher.doFinal(decode(document.getString("ciphertextBase64")))
                try { document = JSONObject(String(plaintext, UTF_8)) } finally { plaintext.fill(0) }
            } finally {
                key.fill(0)
            }
        }
        require(document.optString("schema") == "pass.sync.bundle.v2") { "需要有效的 V2 同步包" }
        val payload = document.getJSONObject("payload")
        require(payload.has("accounts")) { "同步包缺少账号集合" }
        return payload
    }
}
