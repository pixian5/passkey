package com.pass.credentialprovider

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.math.BigInteger
import java.security.AlgorithmParameters
import java.security.KeyFactory
import java.security.MessageDigest
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.security.spec.ECParameterSpec
import java.security.spec.ECPoint
import java.security.spec.ECPublicKeySpec
import java.util.Base64

class PasskeyProtocolTest {
    private fun options() = JSONObject().put("rp", JSONObject().put("id", "example.com"))
        .put("user", JSONObject().put("id", "dXNlcg").put("name", "synthetic"))
        .put("challenge", "Y2hhbGxlbmdl").put("pubKeyCredParams", JSONArray().put(JSONObject().put("alg", -7)))

    @Test fun createAndAssertionUseSharedJwkShapeAndVerifiableSignature() {
        val (record, registration) = PasskeyProtocol.create(options(), "android:apk-key-hash:synthetic")
        assertTrue(record.has("privateJwk"))
        assertTrue(record.has("credentialIdB64u"))
        assertFalse(record.has("privateKeyPkcs8"))
        assertEquals("public-key", registration.getString("type"))
        val assertion = PasskeyProtocol.assertion(JSONObject().put("rpId", "example.com")
            .put("challenge", "bmV3LWNoYWxsZW5nZQ"), record, "android:apk-key-hash:synthetic")
        val decoder = Base64.getUrlDecoder()
        val response = assertion.getJSONObject("response")
        val auth = decoder.decode(response.getString("authenticatorData"))
        assertEquals(0x1d, auth[32].toInt())
        val jwk = record.getJSONObject("publicJwk")
        val parameters = AlgorithmParameters.getInstance("EC").apply { init(ECGenParameterSpec("secp256r1")) }
            .getParameterSpec(ECParameterSpec::class.java)
        val key = KeyFactory.getInstance("EC").generatePublic(ECPublicKeySpec(ECPoint(
            BigInteger(1, decoder.decode(jwk.getString("x"))), BigInteger(1, decoder.decode(jwk.getString("y")))), parameters))
        val verifier = Signature.getInstance("SHA256withECDSA")
        verifier.initVerify(key)
        verifier.update(auth + MessageDigest.getInstance("SHA-256").digest(decoder.decode(response.getString("clientDataJSON"))))
        assertTrue(verifier.verify(decoder.decode(response.getString("signature"))))
    }

    @Test fun clientHashHandlingIsConsistentForCreateAndGet() {
        val native = "android:apk-key-hash:synthetic"
        val browser = "https://example.com"
        val request = JSONObject().put("rpId", "example.com").put("challenge", "YQ")
        val digest = MessageDigest.getInstance("SHA-256").digest("browser-input".toByteArray())
        val (record, created) = PasskeyProtocol.create(options(), browser, digest)
        assertFalse(created.getJSONObject("response").has("clientDataJSON"))
        val signed = PasskeyProtocol.assertion(request, record, browser, digest).getJSONObject("response")
        assertFalse(signed.has("clientDataJSON"))
        val decoder = Base64.getUrlDecoder()
        val jwk = record.getJSONObject("publicJwk")
        val parameters = AlgorithmParameters.getInstance("EC").apply { init(ECGenParameterSpec("secp256r1")) }
            .getParameterSpec(ECParameterSpec::class.java)
        val publicKey = KeyFactory.getInstance("EC").generatePublic(ECPublicKeySpec(ECPoint(
            BigInteger(1, decoder.decode(jwk.getString("x"))), BigInteger(1, decoder.decode(jwk.getString("y")))), parameters))
        val verifier = Signature.getInstance("SHA256withECDSA")
        verifier.initVerify(publicKey)
        verifier.update(decoder.decode(signed.getString("authenticatorData")) + digest)
        assertTrue(verifier.verify(decoder.decode(signed.getString("signature"))))
        for ((origin, hash) in listOf(browser to ByteArray(31), browser to ByteArray(33), native to digest)) {
            assertThrows(IllegalArgumentException::class.java) { PasskeyProtocol.create(options(), origin, hash) }
            assertThrows(IllegalArgumentException::class.java) { PasskeyProtocol.assertion(request, record, origin, hash) }
        }
    }

    @Test fun encryptedSyncRoundTripAndCapacityUseActualWireBytes() {
        val syncKey = Base64.getUrlEncoder().withoutPadding().encodeToString(ByteArray(32) { it.toByte() })
        val payload = JSONObject().put("accounts", JSONArray().put(JSONObject().put("note", "跨端测试")))
            .put("folders", JSONArray()).put("passkeys", JSONArray())
        val wire = AndroidSync.envelope(payload, syncKey)
        val size = wire.toByteArray().size
        assertEquals("跨端测试", AndroidVaultCrypto.importSyncBundle(wire, syncKey)
            .getJSONArray("accounts").getJSONObject(0).getString("note"))
        assertEquals(8388608L, AndroidSync.uploadLimit("0"))
        assertEquals(8388608L, AndroidSync.uploadLimit(null))
        AndroidSync.checkUpload(size, AndroidSync.uploadLimit(size.toString()))
        assertThrows(SyncCapacityException::class.java) { AndroidSync.checkUpload(size, size.toLong() - 1) }
        assertThrows(SyncCapacityException::class.java) { AndroidSync.checkUpload(size, size.toLong(), 413) }
    }

    @Test fun wrongRpAndExcludedAlgorithmsAreRejected() {
        val options = options()
        options.put("attestation", "direct")
        assertThrows(Exception::class.java) { PasskeyProtocol.create(options, "https://example.com") }
        val (record, _) = PasskeyProtocol.create(options().put("attestation", "none"), "https://example.com")
        assertThrows(Exception::class.java) {
            PasskeyProtocol.assertion(JSONObject().put("rpId", "attacker.com").put("challenge", "YQ"), record, "https://attacker.com")
        }
    }

    @Test fun dalRequiresExactPackageSignatureAndCredentialRelation() {
        val statement = """[{"relation":["delegate_permission/common.get_login_creds"],"target":{"namespace":"android_app","package_name":"test.app","sha256_cert_fingerprints":["AA:BB"]}}]"""
        assertTrue(DomainAssociation.verifyDocument(statement, "test.app", listOf("AA:BB")))
        assertFalse(DomainAssociation.verifyDocument(statement, "attacker.app", listOf("AA:BB")))
        assertFalse(DomainAssociation.verifyDocument(statement, "test.app", listOf("CC:DD")))
    }
}
