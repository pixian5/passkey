package com.pass.credentialprovider

import android.content.Context
import android.content.pm.PackageManager
import android.content.pm.SigningInfo
import org.json.JSONArray
import java.net.HttpURLConnection
import java.net.URI
import java.net.URL
import java.security.MessageDigest

/** 原生应用必须以包名与真实签名命中网站 DAL，浏览器来源仍由系统 allowlist 校验。 */
object DomainAssociation {
    fun verifiedOrigin(context: Context, caller: androidx.credentials.provider.CallingAppInfo, rpId: String): String {
        if (caller.isOriginPopulated()) {
            val allowlist = context.assets.open("privileged_apps.json").bufferedReader().use { it.readText() }
            val origin = caller.getOrigin(allowlist) ?: error("浏览器来源不可用")
            val uri = URI(origin)
            val host = uri.host?.lowercase() ?: error("来源主机无效")
            require(uri.scheme == "https" && uri.rawUserInfo == null &&
                (host == rpId.lowercase() || host.endsWith("." + rpId.lowercase()))) { "请求来源与 RP 不匹配" }
            return origin
        }
        requireNativeAssociation(context, rpId, caller.packageName)
        return nativeOrigin(context, caller.packageName)
    }

    fun fingerprints(context: Context, packageName: String): List<String> {
        val info = context.packageManager.getPackageInfo(packageName, PackageManager.GET_SIGNING_CERTIFICATES)
        val signatures = info.signingInfo?.let {
            if (it.hasMultipleSigners()) it.apkContentsSigners else it.signingCertificateHistory
        }.orEmpty()
        return signatures.map { signature ->
            MessageDigest.getInstance("SHA-256").digest(signature.toByteArray())
                .joinToString(":") { "%02X".format(it.toInt() and 255) }
        }
    }

    fun verifyDocument(raw: String, packageName: String, fingerprints: List<String>): Boolean {
        val statements = JSONArray(raw)
        return (0 until statements.length()).any { index ->
            val statement = statements.optJSONObject(index) ?: return@any false
            val relation = statement.optJSONArray("relation") ?: JSONArray()
            val target = statement.optJSONObject("target") ?: return@any false
            val hashes = target.optJSONArray("sha256_cert_fingerprints") ?: JSONArray()
            target.optString("namespace") == "android_app" && target.optString("package_name") == packageName &&
                (0 until relation.length()).any { relation.optString(it) == "delegate_permission/common.get_login_creds" } &&
                (0 until hashes.length()).any { hash -> fingerprints.any { it.equals(hashes.optString(hash), true) } }
        }
    }

    fun verify(context: Context, domain: String, packageName: String): Boolean {
        val host = PassProviderRepository.normalizeDomain(domain)
        require(host.matches(Regex("[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?")) && !host.contains(".."))
        val connection = URL("https://$host/.well-known/assetlinks.json").openConnection() as HttpURLConnection
        connection.instanceFollowRedirects = false
        connection.connectTimeout = 8000
        connection.readTimeout = 8000
        return try {
            if (connection.responseCode != 200) return false
            val bytes = connection.inputStream.use { it.readNBytes(1024 * 1024 + 1) }
            require(bytes.size <= 1024 * 1024)
            verifyDocument(String(bytes, Charsets.UTF_8), packageName, fingerprints(context, packageName))
        } finally { connection.disconnect() }
    }

    fun nativeOrigin(context: Context, packageName: String): String {
        val signature = context.packageManager.getPackageInfo(packageName, PackageManager.GET_SIGNING_CERTIFICATES)
            .signingInfo?.apkContentsSigners?.firstOrNull() ?: error("请求应用签名不可用")
        return "android:apk-key-hash:" + PasskeyProtocol.encode(
            MessageDigest.getInstance("SHA-256").digest(signature.toByteArray()))
    }

    fun passwordSite(context: Context, caller: androidx.credentials.provider.CallingAppInfo): String {
        if (!caller.isOriginPopulated()) return caller.packageName
        val allowlist = context.assets.open("privileged_apps.json").bufferedReader().use { it.readText() }
        val origin = caller.getOrigin(allowlist) ?: error("浏览器来源不可用")
        val uri = URI(origin)
        require(uri.scheme == "https" && uri.rawUserInfo == null && !uri.host.isNullOrBlank())
        return uri.host.lowercase()
    }

    fun requireNativeAssociation(context: Context, rpId: String, packageName: String) {
        require(verify(context, rpId, packageName)) { "请求应用未通过网站域关联验证" }
    }
}
