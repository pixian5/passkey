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
