package com.pass.credentialprovider

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

class AndroidVaultCryptoTest {
    private fun payload() = JSONObject().put("accounts", JSONArray().put(JSONObject()
        .put("recordId", "synthetic-id").put("username", "user")
        .put("password", "synthetic-secret").put("sites", JSONArray().put("test.invalid"))
        .put("note", "synthetic-note")))

    @Test fun passwordProtectsPayloadAndIndexContainsNoSecret() {
        val original = payload()
        val encrypted = AndroidVaultCrypto.encrypt(original, " master ")
        assertFalse(encrypted.contains("synthetic-secret"))
        val index = AndroidVaultCrypto.readIndex(encrypted)
        assertEquals("user", index.getJSONArray("accounts").getJSONObject(0).getString("username"))
        assertFalse(index.toString().contains("password"))
        assertFalse(index.toString().contains("note"))
        assertEquals("synthetic-secret", AndroidVaultCrypto.decrypt(encrypted, " master ")
            .getJSONArray("accounts").getJSONObject(0).getString("password"))
        assertThrows(Exception::class.java) { AndroidVaultCrypto.decrypt(encrypted, "master") }
    }

    @Test fun tamperedIndexAndCiphertextAreRejected() {
        val envelope = JSONObject(AndroidVaultCrypto.encrypt(payload(), "test-password"))
        envelope.put("index", Base64.getEncoder().encodeToString("[]".toByteArray()))
        assertThrows(Exception::class.java) { AndroidVaultCrypto.decrypt(envelope.toString(), "test-password") }
        envelope.put("ciphertext", Base64.getEncoder().encodeToString(ByteArray(48)))
        assertThrows(Exception::class.java) { AndroidVaultCrypto.decrypt(envelope.toString(), "test-password") }
    }

    @Test fun encryptedSyncBundleCanBeImportedWithItsOwnKey() {
        val document = JSONObject().put("schema", "pass.sync.bundle.v2").put("payload", payload())
        val key = ByteArray(32) { 7 }
        val nonce = ByteArray(12) { 3 }
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), GCMParameterSpec(128, nonce))
        cipher.updateAAD("pass.sync.encrypted.v1".toByteArray())
        val envelope = JSONObject().put("schema", "pass.sync.encrypted.v1")
            .put("nonceBase64", Base64.getEncoder().encodeToString(nonce))
            .put("ciphertextBase64", Base64.getEncoder().encodeToString(cipher.doFinal(document.toString().toByteArray())))
        val result = AndroidVaultCrypto.importSyncBundle(envelope.toString(), Base64.getUrlEncoder().withoutPadding().encodeToString(key))
        assertEquals("synthetic-secret", result.getJSONArray("accounts").getJSONObject(0).getString("password"))
        assertThrows(Exception::class.java) { AndroidVaultCrypto.importSyncBundle(envelope.toString(), "bad") }
    }
}
