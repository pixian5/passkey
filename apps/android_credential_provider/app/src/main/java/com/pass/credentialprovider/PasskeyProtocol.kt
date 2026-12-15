package com.pass.credentialprovider

import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.math.BigInteger
import java.nio.ByteBuffer
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.MessageDigest
import java.security.SecureRandom
import java.security.Signature
import java.security.interfaces.ECPublicKey
import java.security.spec.ECGenParameterSpec
import java.security.spec.PKCS8EncodedKeySpec
import java.security.spec.ECPrivateKeySpec
import java.security.AlgorithmParameters
import java.security.interfaces.ECPrivateKey
import java.security.spec.ECParameterSpec
import java.util.Base64

/** 软件同步型 ES256 认证器；匿名证明、真实请求哈希和来源校验不能省略。 */
object PasskeyProtocol {
    private val encoder = Base64.getUrlEncoder().withoutPadding()
    private val decoder = Base64.getUrlDecoder()
    fun encode(value: ByteArray): String = encoder.encodeToString(value)
    private fun sha(value: ByteArray) = MessageDigest.getInstance("SHA-256").digest(value)
    private fun random(size: Int) = ByteArray(size).also(SecureRandom()::nextBytes)

    private fun integer(value: BigInteger): ByteArray {
        val bytes = value.toByteArray()
        return ByteArray(32).also { output ->
            val trimmed = bytes.takeLast(32).toByteArray()
            trimmed.copyInto(output, 32 - trimmed.size)
        }
    }

    private fun bytes(value: ByteArray): ByteArray = when {
        value.size < 24 -> byteArrayOf((0x40 + value.size).toByte()) + value
        value.size < 256 -> byteArrayOf(0x58, value.size.toByte()) + value
        else -> byteArrayOf(0x59, (value.size ushr 8).toByte(), value.size.toByte()) + value
    }
    private fun text(value: String): ByteArray {
        val raw = value.toByteArray()
        return byteArrayOf((0x60 + raw.size).toByte()) + raw
    }

    private fun client(type: String, challenge: String, origin: String): ByteArray {
        require(decoder.decode(challenge).isNotEmpty()) { "挑战不能为空" }
        require(origin.startsWith("https://") || origin.startsWith("android:apk-key-hash:")) { "来源无效" }
        return JSONObject().put("type", type).put("challenge", challenge)
            .put("origin", origin).put("crossOrigin", false).toString().toByteArray()
    }

    // 浏览器通过已校验的来源传入原始摘要，原始字节由调用方持有。
    // 原生请求由本端生成客户端数据，返回的字节必须和签名使用的摘要一致。
    private fun clientResponse(data: ByteArray, origin: String, supplied: ByteArray?): JSONObject {
        if (supplied != null) {
            require(supplied.size == 32) { "客户端哈希长度无效" }
            if (origin.startsWith("https://")) return JSONObject()
            require(MessageDigest.isEqual(supplied, sha(data))) { "客户端哈希与原生请求不符" }
        }
        return JSONObject().put("clientDataJSON", encode(data))
    }

    fun create(request: JSONObject, origin: String, clientHash: ByteArray? = null): Pair<JSONObject, JSONObject> {
        val rp = request.getJSONObject("rp").getString("id").lowercase()
        require(rp.matches(Regex("[a-z0-9.-]+")) && !rp.contains("..")) { "RP 标识无效" }
        require(request.optString("attestation", "none") in listOf("none", "indirect")) { "不支持可验证认证器证明" }
        val params = request.getJSONArray("pubKeyCredParams")
        require((0 until params.length()).any { params.getJSONObject(it).optInt("alg") == -7 }) { "仅支持 ES256" }
        val user = request.getJSONObject("user")
        val userId = user.getString("id")
        require(decoder.decode(userId).size in 1..64) { "用户标识长度无效" }
        val pair = KeyPairGenerator.getInstance("EC").apply { initialize(ECGenParameterSpec("secp256r1")) }.generateKeyPair()
        val public = pair.public as ECPublicKey
        val cose = byteArrayOf(0xa5.toByte(), 0x01, 0x02, 0x03, 0x26, 0x20, 0x01, 0x21) +
            bytes(integer(public.w.affineX)) + byteArrayOf(0x22) + bytes(integer(public.w.affineY))
        val id = random(32)
        val authData = sha(rp.toByteArray()) + byteArrayOf(0x5d) + ByteArray(4) + ByteArray(16) +
            byteArrayOf(0, id.size.toByte()) + id + cose
        val client = client("webauthn.create", request.getString("challenge"), origin)
        val responseData = clientResponse(client, origin, clientHash)
        val attestation = byteArrayOf(0xa3.toByte()) + text("fmt") + text("none") +
            text("authData") + bytes(authData) + text("attStmt") + byteArrayOf(0xa0.toByte())
        val publicJwk = JSONObject().put("kty", "EC").put("crv", "P-256")
            .put("x", encode(integer(public.w.affineX))).put("y", encode(integer(public.w.affineY)))
            .put("ext", true)
        val privateJwk = JSONObject(publicJwk.toString()).put("d", encode(integer((pair.private as ECPrivateKey).s)))
        val record = JSONObject().put("credentialIdB64u", encode(id)).put("rpId", rp)
            .put("userHandleB64u", userId).put("userName", user.optString("name"))
            .put("displayName", user.optString("displayName"))
            .put("privateJwk", privateJwk).put("publicJwk", publicJwk).put("alg", -7)
            .put("mode", "managed").put("createCompatMethod", "android-none").put("signCount", 0)
            .put("backupEligible", true).put("backupState", true)
            .put("createdAtMs", System.currentTimeMillis())
            .put("updatedAtMs", System.currentTimeMillis())
        val response = JSONObject().put("id", encode(id)).put("rawId", encode(id)).put("type", "public-key")
            .put("authenticatorAttachment", "platform")
            .put("response", responseData
                .put("attestationObject", encode(attestation)).put("transports", JSONArray().put("internal").put("hybrid")))
            .put("clientExtensionResults", JSONObject().apply {
                if (request.optJSONObject("extensions")?.optBoolean("credProps") == true)
                    put("credProps", JSONObject().put("rk", true))
            })
        return record to response
    }

    fun assertion(request: JSONObject, record: JSONObject, origin: String, clientHash: ByteArray? = null): JSONObject {
        val rp = request.getString("rpId").lowercase()
        require(record.getString("rpId") == rp && !record.optBoolean("isDeleted") && !record.optBoolean("isPermanentlyDeleted"))
        val allowed = request.optJSONArray("allowCredentials") ?: JSONArray()
        require(allowed.length() == 0 || (0 until allowed.length()).any {
            allowed.getJSONObject(it).getString("id") == record.getString("credentialIdB64u")
        }) { "凭据不属于本次请求" }
        val client = client("webauthn.get", request.getString("challenge"), origin)
        val responseData = clientResponse(client, origin, clientHash)
        val hash = clientHash ?: sha(client)
        // 同步型软件凭据使用零计数器，避免设备之间的递增计数造成误报。
        val authData = sha(rp.toByteArray()) + byteArrayOf(0x1d) + ByteArray(4)
        val jwk = record.getJSONObject("privateJwk")
        require(jwk.optString("kty") == "EC" && jwk.optString("crv") == "P-256")
        val raw = decoder.decode(jwk.getString("d"))
        val signature = try {
            val parameters = AlgorithmParameters.getInstance("EC").apply { init(ECGenParameterSpec("secp256r1")) }
                .getParameterSpec(ECParameterSpec::class.java)
            val key = KeyFactory.getInstance("EC").generatePrivate(ECPrivateKeySpec(BigInteger(1, raw), parameters))
            Signature.getInstance("SHA256withECDSA").run { initSign(key); update(authData + hash); sign() }
        } finally { raw.fill(0) }
        return JSONObject().put("id", record.getString("credentialIdB64u")).put("rawId", record.getString("credentialIdB64u"))
            .put("type", "public-key").put("authenticatorAttachment", "platform")
            .put("response", responseData.put("authenticatorData", encode(authData))
                .put("signature", encode(signature)).put("userHandle", record.getString("userHandleB64u")))
            .put("clientExtensionResults", JSONObject())
    }
}
